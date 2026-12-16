// Explicit Human intake and exact ordinary promotion. Durable queue content,
// receipt nonces and real runtime/reset/Stop ownership qualify a delivery.
// Historical control records never authorize or delay an independent turn.

use crate::acceptance::acceptance_evaluation_followup_admission_locked;
use crate::api::{TurnDispatchDeliveryOutcome, deliver_turn_dispatch_now};
use crate::delegations::{
    DELEGATION_NO_LONGER_STARTABLE_MESSAGE, delegated_child_dispatch_is_blocked_locked,
    reserved_followup_is_admissible_locked, validate_delegation_followup_child_locked,
    worker_queued_followup_expanded_text,
};
use crate::engram::host_adapter::engram_project_for_session_locked;
use crate::engram::mcp_config::{
    claude_runtime_needs_launch, engram_mcp_runtime_config_for_session_locked,
    is_local_root_claude_locked, session_is_acceptance_evaluator_child_locked,
    session_is_read_only_delegation_child_locked,
};
use crate::engram::source::finish_engram_named_root_selection_locked;
use crate::engram::turn_checks::EngramHost;
use crate::engram::unadmitted::{
    ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL, engram_closing_focus_refuses_explicit_start,
    engram_opening_waits_for_predecessor,
};
use crate::orchestrators::transitions::{
    build_orchestrator_destination_prompt, orchestrator_template_session_for_runtime_session,
};
use crate::persist::{
    PersistFence, PersistFenceError, PersistFenceTarget, PersistFenceWaiter,
    PersistSessionWriteStamp,
};
use crate::project_environment::project_environment_for_session_locked;
use crate::prompt_queue::human_queue_choices::HumanResumeOwner;
#[cfg(windows)]
use crate::prompt_queue::prompt_delivery::{PromptDeliveryDisposition, PromptDeliveryResume};
use crate::prompt_queue::prompt_delivery::{
    PromptDeliveryOutcome, mark_prompt_delivery_promoted, receipted_prompt_intent,
};
use crate::prompt_queue::provider_capacity_retry::clear_provider_capacity_retry;
use crate::prompt_queue::queue_pause_reason::{QueuePauseCause, QueuePauseReason};
use crate::prompt_queue::queued_prompt_durability::{
    queued_head_held_for_durability, queued_prompt_held_for_durability,
};
use crate::prompt_queue::queued_turn_owner::QueuedTurnOwner;
use crate::prompt_queue::selection::{
    ordinary_queue_entry_is_runnable, ordinary_queue_position, session_resource_reset_in_progress,
};
use crate::runtime::{DispatchTurnResult, TurnDispatch};
use crate::session::{
    QueuedPromptRecord, QueuedPromptSource, RuntimeToken, prioritize_user_queued_prompts,
    queue_prompt_on_record_with_source, record_has_archived_codex_thread, sync_pending_prompts,
};
use crate::state::{AppState, PersistRequest, QueuePromotionSnapshot, SessionRecord, StateInner};
use crate::turn::{QueuedResumeIntent, StartedQueuedTurn, claude_reset_needs_off_lock_cleanup};
use crate::turns::{make_preview, parse_prompt_image_attachments, stamp_now};
use crate::wire::{
    Agent, ApiError, DelegationRecord, ExplicitPromptOrigin, PendingPrompt, SendMessageRequest,
    SessionLiveActivity, SessionStatus,
};
use anyhow::{Result, anyhow, bail};
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_HUMAN_PROMOTION_CAPTURE_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static TEST_HUMAN_BEFORE_RUNTIME_RESET: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_HUMAN_BEFORE_PROMOTION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_HUMAN_BEFORE_FIFO_CAPTURE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Debug)]
pub(crate) struct HumanPromptOwnerChanged;
impl std::fmt::Display for HumanPromptOwnerChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the human runtime-reset owner changed or is fenced")
    }
}
impl std::error::Error for HumanPromptOwnerChanged {}

#[cfg(test)]
pub(crate) type TestHumanDrainHook = Box<dyn FnOnce() -> std::sync::mpsc::Sender<()> + Send>;
#[cfg(test)]
static TEST_HUMAN_DRAIN_CAPTURE_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(usize, String), TestHumanDrainHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) struct TestHumanDrainHookOwner(pub(crate) (usize, String));
#[cfg(test)]
impl Drop for TestHumanDrainHookOwner {
    fn drop(&mut self) {
        TEST_HUMAN_DRAIN_CAPTURE_HOOKS
            .lock()
            .unwrap()
            .remove(&self.0);
    }
}
#[cfg(test)]
pub(crate) struct TestHumanDrainCompletion(pub(crate) std::sync::mpsc::Sender<()>);
#[cfg(test)]
impl Drop for TestHumanDrainCompletion {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}
#[cfg(test)]
pub(crate) fn install_test_human_drain_capture_hook(
    state: &AppState,
    session_id: &str,
    hook: TestHumanDrainHook,
) -> TestHumanDrainHookOwner {
    let key = (Arc::as_ptr(&state.inner) as usize, session_id.to_owned());
    assert!(
        TEST_HUMAN_DRAIN_CAPTURE_HOOKS
            .lock()
            .unwrap()
            .insert(key.clone(), hook)
            .is_none()
    );
    TestHumanDrainHookOwner(key)
}
#[cfg(test)]
pub(crate) fn run_test_human_drain_capture_hook(
    state: &AppState,
    session_id: &str,
) -> Option<TestHumanDrainCompletion> {
    let key = (Arc::as_ptr(&state.inner) as usize, session_id.to_owned());
    let hook = TEST_HUMAN_DRAIN_CAPTURE_HOOKS.lock().unwrap().remove(&key);
    hook.map(|hook| TestHumanDrainCompletion(hook()))
}

#[cfg(test)]
static TEST_HUMAN_AFTER_PROMOTION_COMMIT_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(usize, String), Box<dyn FnOnce() + Send>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) struct TestHumanAfterPromotionCommitHookOwner((usize, String));
#[cfg(test)]
impl Drop for TestHumanAfterPromotionCommitHookOwner {
    fn drop(&mut self) {
        TEST_HUMAN_AFTER_PROMOTION_COMMIT_HOOKS
            .lock()
            .unwrap()
            .remove(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn install_test_human_after_promotion_commit_hook(
    state: &AppState,
    session_id: &str,
    hook: Box<dyn FnOnce() + Send>,
) -> TestHumanAfterPromotionCommitHookOwner {
    let key = (Arc::as_ptr(&state.inner) as usize, session_id.to_owned());
    assert!(
        TEST_HUMAN_AFTER_PROMOTION_COMMIT_HOOKS
            .lock()
            .unwrap()
            .insert(key.clone(), hook)
            .is_none()
    );
    TestHumanAfterPromotionCommitHookOwner(key)
}

#[cfg(test)]
fn run_test_human_after_promotion_commit_hook(state: &AppState, session_id: &str) {
    let key = (Arc::as_ptr(&state.inner) as usize, session_id.to_owned());
    if let Some(hook) = TEST_HUMAN_AFTER_PROMOTION_COMMIT_HOOKS
        .lock()
        .unwrap()
        .remove(&key)
    {
        hook();
    }
}

#[cfg(test)]
static TEST_HUMAN_BEFORE_FAILURE_SETTLEMENT_LOCK_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(usize, String), Box<dyn FnOnce() + Send>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) struct TestHumanBeforeFailureSettlementLockHookOwner((usize, String));
#[cfg(test)]
impl Drop for TestHumanBeforeFailureSettlementLockHookOwner {
    fn drop(&mut self) {
        TEST_HUMAN_BEFORE_FAILURE_SETTLEMENT_LOCK_HOOKS
            .lock()
            .unwrap()
            .remove(&self.0);
    }
}

#[cfg(test)]
pub(crate) fn install_test_human_before_failure_settlement_lock_hook(
    state: &AppState,
    session_id: &str,
    hook: Box<dyn FnOnce() + Send>,
) -> TestHumanBeforeFailureSettlementLockHookOwner {
    let key = (Arc::as_ptr(&state.inner) as usize, session_id.to_owned());
    assert!(
        TEST_HUMAN_BEFORE_FAILURE_SETTLEMENT_LOCK_HOOKS
            .lock()
            .unwrap()
            .insert(key.clone(), hook)
            .is_none()
    );
    TestHumanBeforeFailureSettlementLockHookOwner(key)
}

#[cfg(test)]
fn run_test_human_before_failure_settlement_lock_hook(state: &AppState, session_id: &str) {
    let key = (Arc::as_ptr(&state.inner) as usize, session_id.to_owned());
    if let Some(hook) = TEST_HUMAN_BEFORE_FAILURE_SETTLEMENT_LOCK_HOOKS
        .lock()
        .unwrap()
        .remove(&key)
    {
        hook();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct HumanPromptTurn {
    pub(crate) prompt_id: String,
    pub(crate) generation: u64,
}

pub(crate) fn explicit_human_request(request: &SendMessageRequest) -> bool {
    request.source_session_id.is_none() && request.source_mailbox.is_none()
}

pub(crate) fn human_prompt_turn_is_current(record: &SessionRecord) -> bool {
    record
        .human_prompt_turn
        .as_ref()
        .is_some_and(|owner| owner.generation == record.active_turn_generation)
}

pub(crate) fn human_prompt_handoff_allowed(record: &SessionRecord, generation: u64) -> bool {
    record.human_prompt_turn.as_ref().is_some_and(|owner| {
        owner.generation == generation
            && generation == record.active_turn_generation
            && record.queued_prompts.iter().any(|queued| {
                queued.pending_prompt.id == owner.prompt_id
                    && queued.source == QueuedPromptSource::Human
                    && queued.pending_prompt.source.is_none()
                    && queued.engram_ordinary_handoff
                    && queued.promoted_message_index.is_some()
            })
    })
}

pub(crate) enum HumanPromptDrain {
    Absent,
    /// The Human head is currently held, rolled back, or awaiting off-thread
    /// persistence confirmation; callers must stop draining without falling
    /// through to non-Human prompts.
    Held,
    Started(StartedQueuedTurn),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HumanPersistenceConfirmMode {
    Synchronous,
    /// Confirm the Human promotion row fence on `persist_settlement_lifetime`
    /// so shared runtime event readers (such as the shared Codex app-server
    /// reader) never block or exit on one session's persistence delay.
    AsyncBackground,
}

struct PendingHumanPromotionConfirmation {
    started: StartedQueuedTurn,
    unsent: Option<UnsentHumanPromotion>,
    retry_after_deadline: bool,
    image: HumanPromptPersistenceImage,
    waiter: PersistFenceWaiter,
    deadline: std::time::Instant,
}

const HUMAN_PROMPT_PERSISTENCE_BUDGET: std::time::Duration = std::time::Duration::from_secs(20);
// Writer stalls can outlast the interactive deadline. Keep one recovery
// wake pending while the writer catches up without blocking a reader.
pub(crate) const HUMAN_PROMPT_RECOVERY_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(120);

// The original dispatch remains on this stack until its row is acknowledged.
// Only this exact promotion can be undone without risking a provider replay.
pub(crate) struct UnsentHumanPromotion {
    snapshot: QueuePromotionSnapshot,
    owner: QueuedTurnOwner,
    row: PersistSessionWriteStamp,
    generations: HumanIntakeGenerations,
    body_sequence: u64,
    message_start: usize,
    history_stamp: u64,
    preview: String,
    activity: Option<SessionLiveActivity>,
    /// Pause epoch of the automatic persistence-recovery pause cleared by this
    /// promotion, if any. Shutdown rollback releases only that owned pause and
    /// never clears an operator pause.
    auto_recovery_pause_owned: Option<u64>,
}

impl UnsentHumanPromotion {
    pub(crate) fn capture(
        record: &SessionRecord,
        snapshot: QueuePromotionSnapshot,
        queued: &QueuedPromptRecord,
    ) -> Option<Self> {
        let owner = QueuedTurnOwner::capture_promoted(record)?;
        if owner.prompt_id != queued.pending_prompt.id
            || owner.write_ahead.is_some()
            || queued.promoted_message_index.is_some()
        {
            return None;
        }
        Some(Self {
            snapshot,
            owner,
            row: PersistSessionWriteStamp::capture(record),
            generations: HumanIntakeGenerations::capture(record),
            body_sequence: record.body_sequence.value,
            message_start: record.message_start_index,
            history_stamp: record.prompt_history_mutation_stamp,
            preview: record.session.preview.clone(),
            activity: record.session.live_activity.clone(),
            auto_recovery_pause_owned: None,
        })
    }

    pub(crate) fn with_auto_recovery_pause_owned(mut self, pause_epoch: Option<u64>) -> Self {
        self.auto_recovery_pause_owned = pause_epoch;
        self
    }

    fn matches(&self, record: &SessionRecord, dispatch: &TurnDispatch) -> bool {
        self.matches_identity(
            record,
            dispatch.runtime_token(),
            dispatch.active_turn_generation(),
        )
    }

    fn matches_identity(
        &self,
        record: &SessionRecord,
        runtime_token: &RuntimeToken,
        active_turn_generation: u64,
    ) -> bool {
        self.owner.matches(record)
            && self.generations == HumanIntakeGenerations::capture(record)
            && self.owner.active_turn_generation == active_turn_generation
            && PersistSessionWriteStamp::capture(record).covers(&self.row)
            && record.runtime.matches_runtime_token(runtime_token)
            && !record.runtime_stop_in_progress
            && record.session.status == SessionStatus::Active
            && record.body_sequence.value == self.body_sequence
            && record.message_start_index == self.message_start
            && record.prompt_history_mutation_stamp == self.history_stamp
            && record.session.preview == self.preview
            && record.session.live_activity == self.activity
            && human_prompt_handoff_allowed(record, self.owner.active_turn_generation)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct HumanIntakeGenerations {
    pause: u64,
    stop: u64,
    turn: u64,
    operator_stop: u64,
}

impl HumanIntakeGenerations {
    pub(crate) fn capture(record: &SessionRecord) -> Self {
        Self {
            pause: record.auto_dispatch_pause_epoch,
            stop: record.runtime_stop_generation,
            turn: record.active_turn_generation,
            operator_stop: record.operator_stop_generation,
        }
    }

    fn matches_operator_stop(self, record: &SessionRecord) -> bool {
        self.operator_stop == record.operator_stop_generation
    }
}

fn human_queue_entry_is_eligible(
    _inner: &StateInner,
    record: &SessionRecord,
    queued: &QueuedPromptRecord,
    _instance: &str,
) -> bool {
    queued.source == QueuedPromptSource::Human
        && queued.pending_prompt.source.is_none()
        && ordinary_queue_entry_is_runnable(record, queued)
}

pub(crate) struct HumanResetTarget<'a> {
    pub(crate) prompt_id: &'a str,
    pub(crate) intent: &'a str,
    pub(crate) explicit: bool,
    pub(crate) intake: Option<HumanIntakeGenerations>,
}

pub(crate) fn require_human_runtime_reset_owner(
    inner: &StateInner,
    session_id: &str,
    instance: &str,
    target: &HumanResetTarget<'_>,
) -> Result<()> {
    let index = inner
        .find_session_index(session_id)
        .ok_or_else(|| anyhow!(HumanPromptOwnerChanged))?;
    let record = &inner.sessions[index];
    if target
        .intake
        .is_some_and(|intake| !intake.matches_operator_stop(record))
    {
        return Err(anyhow!(HumanPromptOwnerChanged));
    }
    let Some(position) = record
        .queued_prompts
        .iter()
        .position(|queued| queued.pending_prompt.id == target.prompt_id)
    else {
        return Err(anyhow!(HumanPromptOwnerChanged));
    };
    if !human_position_may_start(inner, record, position, target.explicit)
        || human_start_is_held(
            inner,
            index,
            &record.queued_prompts[position],
            target.explicit,
        )
        || !record.queued_prompts.iter().any(|queued| {
            queued.pending_prompt.id == target.prompt_id
                && receipted_prompt_intent(queued) == target.intent
                && human_queue_entry_is_eligible(inner, record, queued, instance)
        })
    {
        return Err(anyhow!(HumanPromptOwnerChanged));
    }
    Ok(())
}

#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct HumanResetResume {
    pub(crate) prompt_id: String,
    pub(crate) resume: PromptDeliveryResume,
}

#[cfg(windows)]
pub(crate) fn capture_human_reset_resume(
    record: &SessionRecord,
    prompt_id: &str,
) -> Option<HumanResetResume> {
    Some(HumanResetResume {
        prompt_id: prompt_id.to_owned(),
        resume: record
            .prompt_deliveries
            .get(prompt_id)?
            .resume
            .as_ref()?
            .clone(),
    })
}

#[cfg(windows)]
pub(crate) fn transfer_human_reset_resume(
    record: &mut SessionRecord,
    saved: &HumanResetResume,
    generation: u64,
) -> bool {
    if record.runtime_stop_generation != generation
        || record.active_turn_generation != saved.resume.active_turn_generation
        || record.auto_dispatch_pause_epoch != saved.resume.pause_epoch
        || record.queued_prompts.front().is_none_or(|head| {
            head.pending_prompt.id != saved.prompt_id
                || receipted_prompt_intent(head) != saved.resume.intent
        })
        || record
            .prompt_deliveries
            .get(&saved.prompt_id)
            .is_none_or(|delivery| {
                delivery.disposition != PromptDeliveryDisposition::HandingOff
                    || delivery.turn_generation.is_some()
                    || !delivery.write_ahead_acknowledged
                    || delivery.write_ahead != saved.resume.write_ahead
                    || delivery.resume.as_ref() != Some(&saved.resume)
            })
    {
        return false;
    }
    // Only this successful exact reset advances the already accepted local
    // continuation. No external Stop, pause, edit, nonce or choice is replaced.
    record
        .prompt_deliveries
        .get_mut(&saved.prompt_id)
        .unwrap()
        .resume
        .as_mut()
        .unwrap()
        .stop_generation = generation;
    true
}

fn human_position_may_start(
    _inner: &StateInner,
    record: &SessionRecord,
    position: usize,
    explicit: bool,
) -> bool {
    !record
        .queued_prompts
        .iter()
        .take(position)
        .any(|queued| queued_prompt_held_for_durability(record, queued))
        && record.queued_prompts.iter().take(position).all(|queued| {
            !ordinary_queue_entry_is_runnable(record, queued)
                || (explicit
                    && record.orchestrator_auto_dispatch_blocked
                    && matches!(
                        queued.source,
                        QueuedPromptSource::Mailbox
                            | QueuedPromptSource::TypedMailbox
                            | QueuedPromptSource::Orchestrator
                    ))
        })
}

fn human_start_is_held(
    inner: &StateInner,
    index: usize,
    queued: &QueuedPromptRecord,
    explicit: bool,
) -> bool {
    let record = &inner.sessions[index];
    engram_opening_waits_for_predecessor(record)
        || !record.is_local_session()
        || delegated_child_dispatch_is_blocked_locked(inner, index)
        || matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        )
        || record.runtime_stop_in_progress
        || record.engram.observation_delete_requested
        || session_resource_reset_in_progress(inner, record)
        || record.codex_terminal_identity_unresolved
        || record_has_archived_codex_thread(record)
        || record
            .codex_delegation_release
            .as_ref()
            .is_some_and(|release| {
                release
                    .outcome
                    .lock()
                    .expect("Codex release mutex poisoned")
                    .is_none()
            })
        || (record.orchestrator_auto_dispatch_blocked && !explicit)
        || queued_prompt_held_for_durability(record, queued)
}

impl AppState {
    // Test convenience entry point. User-facing handlers use the acceptance-
    // tracking variant below; automated sends continue through dispatch_turn.
    #[cfg(test)]
    pub(crate) fn dispatch_human_turn(
        &self,
        session_id: &str,
        request: SendMessageRequest,
    ) -> Result<DispatchTurnResult, ApiError> {
        self.dispatch_human_turn_with_acceptance(session_id, request, &mut None)
    }

    pub(crate) fn dispatch_human_turn_with_acceptance(
        &self,
        session_id: &str,
        request: SendMessageRequest,
        accepted_prompt_id: &mut Option<String>,
    ) -> Result<DispatchTurnResult, ApiError> {
        let _acceptance = self.reserve_direct_requester_acceptance_prompt(session_id, &request)?;
        self.dispatch_human_turn_with_followup(session_id, request, None, accepted_prompt_id)
    }

    pub(crate) fn dispatch_human_turn_with_followup(
        &self,
        session_id: &str,
        request: SendMessageRequest,
        followup: Option<&DelegationRecord>,
        accepted_prompt_id: &mut Option<String>,
    ) -> Result<DispatchTurnResult, ApiError> {
        // Check the original request, never the result of display-name lookup:
        // an unknown/deleted peer must not become an explicit human.
        if !explicit_human_request(&request) {
            return self.dispatch_turn_with_followup(session_id, request, followup);
        }
        if self.remote_session_target(session_id)?.is_some() {
            if followup.is_some() {
                return Err(ApiError::conflict(
                    "remote delegation follow-up is not supported",
                ));
            }
            self.proxy_remote_turn_dispatch_with_origin(
                session_id,
                request,
                Some(ExplicitPromptOrigin::Human),
            )?;
            return Ok(DispatchTurnResult::Queued);
        }
        // A refused relay carrier remains intact, but the existing explicit
        // user-priority policy may activate independent work ahead of it.
        let refused_relay = self
            .revalidate_queued_mailbox_wakeups_before_dispatch(session_id)
            .err()
            .and_then(|_| {
                let inner = self.inner.lock().expect("state mutex poisoned");
                let index = inner.find_session_index(session_id)?;
                let record = &inner.sessions[index];
                record
                    .queued_prompts
                    .front()?
                    .pending_prompt
                    .source
                    .as_ref()?
                    .mailbox
                    .as_ref()
                    .filter(|source| source.mailbox_id.starts_with("relay-mailbox-"))?;
                QueuedTurnOwner::capture(record)
            });
        let mut prompt = request.text.trim().to_owned();
        let mut expanded = request
            .expanded_text
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty() && *text != prompt)
            .map(str::to_owned);
        let attachments = parse_prompt_image_attachments(&request.attachments)?;
        if prompt.is_empty() && attachments.is_empty() {
            return Err(ApiError::bad_request("prompt cannot be empty"));
        }
        // A local Codex prompt is accepted only while the Codex account admits
        // work, before any provider preflight such as restoring an archived
        // child. The launch admission lasts until the start below, so no
        // account action begins between this intake and the start.
        let _codex_admission = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner
                .find_visible_session_index(session_id)
                .is_some_and(|index| delegated_child_dispatch_is_blocked_locked(&inner, index))
                && !reserved_followup_is_admissible_locked(&inner, session_id, followup)
            {
                return Err(ApiError::conflict(DELEGATION_NO_LONGER_STARTABLE_MESSAGE));
            }
            let admission = match inner
                .find_visible_session_index(session_id)
                .map(|index| &inner.sessions[index])
            {
                Some(record)
                    if record.session.agent == Agent::Codex && record.is_local_session() =>
                {
                    Some(
                        self.codex_account
                            .admit_launch()
                            .map_err(|error| ApiError::conflict(error.to_string()))?,
                    )
                }
                _ => None,
            };
            admission
        };
        let review_recut = self.capture_followup_review_recut(followup)?;
        self.prepare_codex_child_followup(session_id)?;
        self.refresh_followup_review_custody(review_recut.as_ref())?;
        let (accepted_id, fence, intake_generations) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            if delegated_child_dispatch_is_blocked_locked(&inner, index)
                && !reserved_followup_is_admissible_locked(&inner, session_id, followup)
            {
                return Err(ApiError::conflict(DELEGATION_NO_LONGER_STARTABLE_MESSAGE));
            }
            if let Some(previous) = followup {
                validate_delegation_followup_child_locked(
                    &inner,
                    session_id,
                    !attachments.is_empty(),
                )?;
                if !reserved_followup_is_admissible_locked(&inner, session_id, followup) {
                    return Err(ApiError::conflict(
                        "delegation changed during human follow-up admission",
                    ));
                }
                self.validate_followup_review_custody_locked(&inner, previous)?;
                acceptance_evaluation_followup_admission_locked(&inner, previous)?;
            }
            let record = &inner.sessions[index];
            if record.codex_terminal_identity_unresolved || record_has_archived_codex_thread(record)
            {
                return Err(ApiError::conflict(
                    "the runtime's terminal identity must be resolved before sending",
                ));
            }
            // On a paused queue only this Send itself could start its prompt,
            // and it cannot while the ended turn is still closing. Refused
            // before intake, the draft stays with its sender; accepted, it
            // would sit behind the pause that the release never passes.
            if engram_closing_focus_refuses_explicit_start(record) {
                return Err(ApiError::conflict(ENGRAM_CLOSING_FOCUS_PENDING_REFUSAL));
            }
            if let Some(template) =
                orchestrator_template_session_for_runtime_session(&inner, session_id)
            {
                let rendered = build_orchestrator_destination_prompt(
                    &inner.sessions[index],
                    &template.instructions,
                    expanded.as_deref().unwrap_or(&prompt),
                );
                if expanded.is_some() {
                    expanded = Some(rendered.clone());
                }
                prompt = rendered;
            }
            let intake_before = inner.sessions[index].clone();
            let id = inner.next_message_id();
            let record = &mut inner.sessions[index];
            clear_provider_capacity_retry(record);
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: id.clone(),
                    timestamp: stamp_now(),
                    text: prompt,
                    expanded_text: expanded,
                    source: None,
                    attachments: attachments
                        .iter()
                        .map(|item| item.metadata.clone())
                        .collect(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                attachments,
                QueuedPromptSource::Human,
            );
            if refused_relay
                .as_ref()
                .is_some_and(|owner| owner.matches(record))
                && !queued_head_held_for_durability(record)
                && record
                    .queued_prompts
                    .front()
                    .is_some_and(|head| ordinary_queue_entry_is_runnable(record, head))
            {
                prioritize_user_queued_prompts(record);
            }
            inner.stamp_session_at_index(index);
            if let Err(error) = self.commit_followup_prompt_locked_for_session(
                &mut inner,
                followup,
                &id,
                true,
                Some(session_id),
            ) {
                // Nothing has been promoted or handed off. An error response
                // leaves the draft with the caller, never an executable copy.
                // The follow-up helper owns its delegation/runtime rollback;
                // only restore the queue there, keeping that cleanup intact.
                if followup.is_none() {
                    inner.sessions[index] = intake_before;
                } else {
                    inner.sessions[index].queued_prompts = intake_before.queued_prompts;
                    sync_pending_prompts(&mut inner.sessions[index]);
                }
                inner.stamp_session_at_index(index);
                let restored = self.persist_internal_locked(&inner);
                self.publish_state_locked(&inner);
                let detail = match restored {
                    Ok(()) => format!("failed to persist human prompt: {error:#}"),
                    Err(restore) => format!(
                        "failed to persist human prompt: {error:#}; failed persisting intake rollback: {restore:#}"
                    ),
                };
                return Err(ApiError::internal(detail));
            }
            // This invocation owns a committed envelope, even if final provider
            // delivery instead attempts an older ordinary FIFO head.
            *accepted_prompt_id = Some(id.clone());
            (
                id,
                human_prompt_persistence_fence(&inner, session_id),
                HumanIntakeGenerations::capture(&inner.sessions[index]),
            )
        };
        let confirmation = fence
            .map_err(HumanPromptPersistenceFailure::Local)
            .and_then(|image| self.confirm_human_prompt_persistence_typed(image));
        if let Err(error) = confirmation {
            let deadline = followup.is_none()
                && matches!(
                    error,
                    HumanPromptPersistenceFailure::Acknowledgement(PersistFenceError::Deadline)
                );
            return Ok(self.retain_accepted_human_start_failure_if_current(
                session_id,
                &accepted_id,
                &error.into_api_error().message,
                Some(intake_generations),
                deadline,
            ));
        }
        let started = match self.start_human_queued_turn_owned(
            session_id,
            true,
            None,
            Some(intake_generations),
        ) {
            Ok(started) => started,
            Err(error) => {
                return Ok(self.retain_accepted_human_start_failure_if_current(
                    session_id,
                    &accepted_id,
                    &format!("{error:#}"),
                    Some(intake_generations),
                    false,
                ));
            }
        };
        match started {
            HumanPromptDrain::Started(started) => {
                Ok(DispatchTurnResult::DispatchedAfterQueue(started.dispatch))
            }
            HumanPromptDrain::Absent => {
                #[cfg(test)]
                if let Some(hook) =
                    TEST_HUMAN_BEFORE_FIFO_CAPTURE.with(|slot| slot.borrow_mut().take())
                {
                    hook();
                }
                // A new explicit Send also activates an older dormant FIFO
                // head. Its exact ordinary queue owner remains required;
                // missing historical delivery disposition is never inferred.
                let owner = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    inner.find_session_index(session_id).and_then(|index| {
                        let record = &inner.sessions[index];
                        if !intake_generations.matches_operator_stop(record) {
                            return None;
                        }
                        let accepted = record
                            .queued_prompts
                            .iter()
                            .find(|row| row.pending_prompt.id == accepted_id)?;
                        let mut owner = QueuedTurnOwner::capture(record)?;
                        owner.required_queued_prompt =
                            Some((accepted_id.clone(), receipted_prompt_intent(accepted)));
                        Some(owner)
                    })
                };
                let started = owner
                    .map(|owner| {
                        self.dispatch_next_queued_turn_for_resume_with_prompt(
                            session_id,
                            owner,
                            QueuedResumeIntent::HumanSend(intake_generations),
                        )
                    })
                    .transpose();
                let started = match started {
                    Ok(started) => started.flatten(),
                    Err(error) => {
                        return Ok(self.retain_accepted_human_start_failure_if_current(
                            session_id,
                            &accepted_id,
                            &format!("{error:#}"),
                            Some(intake_generations),
                            false,
                        ));
                    }
                };
                Ok(match started {
                    Some(started) => DispatchTurnResult::DispatchedAfterQueue(started.dispatch),
                    None => DispatchTurnResult::Queued,
                })
            }
            HumanPromptDrain::Held => Ok(DispatchTurnResult::Queued),
        }
    }

    // Intake has already committed this exact new envelope. Reporting it as
    // unsent would make the UI restore a draft that can be submitted twice.
    // Keep its original id/content and surface a retryable session failure;
    // never disturb a concurrent runtime/Stop owner or old control evidence.
    pub(crate) fn retain_accepted_human_start_failure(
        &self,
        session_id: &str,
        prompt_id: &str,
        reason: &str,
    ) -> DispatchTurnResult {
        self.retain_accepted_human_start_failure_if_current(
            session_id, prompt_id, reason, None, false,
        )
    }

    fn retain_accepted_human_start_failure_if_current(
        &self,
        session_id: &str,
        prompt_id: &str,
        reason: &str,
        intake: Option<HumanIntakeGenerations>,
        persistence_deadline: bool,
    ) -> DispatchTurnResult {
        eprintln!(
            "human prompt> session={session_id} prompt={prompt_id} retained after start failure: {reason}"
        );
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let mut recovery = None;
        if let Some(index) = inner.find_visible_session_index(session_id) {
            let record = &mut inner.sessions[index];
            if intake.is_some_and(|expected| {
                let current = HumanIntakeGenerations::capture(record);
                expected.operator_stop != current.operator_stop
                    || (persistence_deadline && expected != current)
            }) {
                return DispatchTurnResult::Queued;
            }
            if record.queued_prompts.iter().any(|queued| {
                queued.source == QueuedPromptSource::Human && queued.pending_prompt.id == prompt_id
            }) && !record.runtime_stop_in_progress
                && !matches!(
                    record.session.status,
                    SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                )
            {
                let retry = persistence_deadline
                    && !record.orchestrator_auto_dispatch_blocked
                    && !record.engram.operator_paused;
                record
                    .pause_auto_dispatch(QueuePauseReason::now(QueuePauseCause::HumanStartFailed));
                record.session.status = SessionStatus::Error;
                let unsent = record
                    .queued_prompts
                    .iter()
                    .find(|queued| queued.pending_prompt.id == prompt_id)
                    .is_some_and(|queued| ordinary_queue_entry_is_runnable(record, queued));
                let hint = if unsent {
                    "Resume retries the retained prompt."
                } else {
                    "Content retained; delivery confirmation requires recovery before replay."
                };
                record.session.preview = if persistence_deadline && unsent {
                    "Persistence acknowledgement missed its deadline. Resume the queued prompt."
                        .to_owned()
                } else {
                    format!("Human prompt queued; start failed: {reason}. {hint}")
                };
                inner.stamp_session_at_index(index);
                if let Err(error) = self.commit_session_locked(&mut inner, session_id) {
                    eprintln!(
                        "human prompt> session={session_id} prompt={prompt_id} start failed: {reason}; failed recording the retained queue failure: {error:#}"
                    );
                } else if retry && unsent {
                    recovery = Self::human_persistence_recovery(&inner.sessions[index], prompt_id);
                }
            }
        }
        drop(inner);
        if let Some((owner, minimum)) = recovery {
            self.retry_human_after_persistence_deadline(session_id, owner, minimum);
        }
        DispatchTurnResult::Queued
    }

    fn human_persistence_recovery(
        record: &SessionRecord,
        prompt_id: &str,
    ) -> Option<(HumanResumeOwner, PersistSessionWriteStamp)> {
        let queue = QueuedTurnOwner::capture(record)?;
        if queue.prompt_id != prompt_id
            || queue.promoted_message_index.is_some()
            || queue.write_ahead.is_some()
            || record
                .queued_prompts
                .get(ordinary_queue_position(record)?)?
                .source
                != QueuedPromptSource::Human
        {
            return None;
        }
        let mut owner = HumanResumeOwner::capture(record, queue)?;
        let minimum = PersistSessionWriteStamp::capture(record);
        owner.persistence_recovery = Some(minimum.clone());
        owner.matches(record).then_some((owner, minimum))
    }

    fn release_owned_persistence_recovery_pause_on_shutdown(
        &self,
        session_id: &str,
        owner: &HumanResumeOwner,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if !(self.host_is_shutting_down() || self.persist_settlement_lifetime.is_stopped()) {
            return;
        }
        let Some(index) = inner.find_visible_session_index(session_id) else {
            return;
        };
        let record = &mut inner.sessions[index];
        if !owner.matches(record) || record.engram.operator_paused {
            return;
        }
        let Some(head) = record
            .queued_prompts
            .iter()
            .find(|queued| queued.pending_prompt.id == owner.queue.prompt_id)
            .filter(|queued| ordinary_queue_entry_is_runnable(record, queued))
        else {
            return;
        };
        let preview = make_preview(&head.pending_prompt.text);
        if record.orchestrator_auto_dispatch_blocked
            && record
                .queue_pause_reason
                .as_ref()
                .is_some_and(|reason| reason.cause == QueuePauseCause::HumanStartFailed)
        {
            record.set_auto_dispatch_blocked(false);
            if record.session.status == SessionStatus::Error {
                record.session.status = SessionStatus::Idle;
            }
            record.session.preview = preview;
            inner.stamp_session_at_index(index);
        }
    }

    fn retry_human_after_persistence_deadline(
        &self,
        session_id: &str,
        owner: HumanResumeOwner,
        minimum: PersistSessionWriteStamp,
    ) {
        let clock = self.engram_budget_clock();
        let (fence, _) = PersistFence::new_with_clock(
            PersistFenceTarget::HumanPromptRow {
                session_id: session_id.to_owned(),
                minimum: minimum.clone(),
            },
            clock.now() + HUMAN_PROMPT_RECOVERY_BUDGET,
            clock,
        );
        let state = self.clone();
        let session_id = session_id.to_owned();
        let fence = fence
            .retain_across_write_failures()
            .on_resolved(move |result| {
                match result {
                    Ok(()) => {
                        if state.host_is_shutting_down()
                            || state.persist_settlement_lifetime.is_stopped()
                        {
                            state.release_owned_persistence_recovery_pause_on_shutdown(
                                &session_id,
                                &owner,
                            );
                            return;
                        }
                        // Promotion waits for its own durable image. The writer must be
                        // free to acknowledge it, and this caller may have no Tokio runtime.
                        let settlement_lifetime = state.persist_settlement_lifetime.clone();
                        let log_session_id = session_id.clone();
                        let fallback_state = state.clone();
                        let fallback_session_id = session_id.clone();
                        let owner_slot =
                            std::sync::Arc::new(std::sync::Mutex::new(Some(owner)));
                        let worker_owner = owner_slot.clone();
                        match settlement_lifetime.spawn("human-prompt-persistence-retry", move || {
                            let Some(mut owner) = worker_owner
                                .lock()
                                .expect("human recovery owner mutex poisoned")
                                .take()
                            else {
                                return;
                            };
                            if state.host_is_shutting_down() {
                                state.release_owned_persistence_recovery_pause_on_shutdown(
                                    &session_id,
                                    &owner,
                                );
                                return;
                            }
                            match state.start_human_queued_turn_owned_with_mode(
                                &session_id,
                                true,
                                Some(&mut owner),
                                None,
                                HumanPersistenceConfirmMode::AsyncBackground,
                            ) {
                                Ok(HumanPromptDrain::Started(started)) => {
                                    let _ = deliver_turn_dispatch_now(&state, started.dispatch);
                                }
                                Ok(HumanPromptDrain::Held) if state.host_is_shutting_down() => {
                                    state.release_owned_persistence_recovery_pause_on_shutdown(
                                        &session_id,
                                        &owner,
                                    );
                                }
                                Ok(HumanPromptDrain::Absent | HumanPromptDrain::Held) => {}
                                Err(error) if error.is::<HumanPromptOwnerChanged>() => {}
                                Err(error) => {
                                    eprintln!("human prompt> session={session_id} persistence recovery failed: {error:#}");
                                }
                            }
                        }) {
                            Ok(true) => {}
                            Ok(false) => {
                                if let Some(owner) = owner_slot
                                    .lock()
                                    .expect("human recovery owner mutex poisoned")
                                    .take()
                                {
                                    fallback_state
                                        .release_owned_persistence_recovery_pause_on_shutdown(
                                            &fallback_session_id,
                                            &owner,
                                        );
                                } else {
                                    eprintln!(
                                        "human prompt> suppressed persistence recovery for session `{log_session_id}` during persist shutdown; the prompt stays held"
                                    );
                                }
                            }
                            Err(error) => eprintln!(
                                "human prompt> could not start persistence recovery; the prompt stays held: {error}"
                            ),
                        }
                    }
                    Err(PersistFenceError::Shutdown) => {
                        state.release_owned_persistence_recovery_pause_on_shutdown(
                            &session_id,
                            &owner,
                        );
                    }
                    Err(PersistFenceError::WorkerStopped | PersistFenceError::Deadline)
                        if state.host_is_shutting_down()
                            || state.persist_settlement_lifetime.is_stopped() =>
                    {
                        state.release_owned_persistence_recovery_pause_on_shutdown(
                            &session_id,
                            &owner,
                        );
                    }
                    Err(PersistFenceError::Deadline) => {
                        let settlement_lifetime = state.persist_settlement_lifetime.clone();
                        let log_session_id = session_id.clone();
                        let fallback_state = state.clone();
                        let fallback_session_id = session_id.clone();
                        let owner_slot =
                            std::sync::Arc::new(std::sync::Mutex::new(Some(owner)));
                        let worker_owner = owner_slot.clone();
                        match settlement_lifetime.spawn("human-prompt-persistence-retry-rearm", move || {
                            let Some(owner) = worker_owner
                                .lock()
                                .expect("human recovery owner mutex poisoned")
                                .take()
                            else {
                                return;
                            };
                            if state.host_is_shutting_down() {
                                state.release_owned_persistence_recovery_pause_on_shutdown(
                                    &session_id,
                                    &owner,
                                );
                                return;
                            }
                            let still_owned = {
                                let inner = state.inner.lock().expect("state mutex poisoned");
                                inner
                                    .find_visible_session_index(&session_id)
                                    .is_some_and(|index| owner.matches(&inner.sessions[index]))
                            };
                            if still_owned {
                                if state.host_is_shutting_down() {
                                    state.release_owned_persistence_recovery_pause_on_shutdown(
                                        &session_id,
                                        &owner,
                                    );
                                } else {
                                    state.retry_human_after_persistence_deadline(
                                        &session_id,
                                        owner,
                                        minimum,
                                    );
                                }
                            }
                        }) {
                            Ok(true) => {}
                            Ok(false) => {
                                if let Some(owner) = owner_slot
                                    .lock()
                                    .expect("human recovery owner mutex poisoned")
                                    .take()
                                {
                                    fallback_state
                                        .release_owned_persistence_recovery_pause_on_shutdown(
                                            &fallback_session_id,
                                            &owner,
                                        );
                                } else {
                                    eprintln!(
                                        "human prompt> suppressed persistence recovery re-arm for session `{log_session_id}` during persist shutdown; the prompt stays held"
                                    );
                                }
                            }
                            Err(error) => eprintln!(
                                "human prompt> could not start persistence recovery re-arm; the prompt stays held: {error}"
                            ),
                        }
                    }
                    Err(_) => {}
                }
            });
        // If the writer stops or refuses this fence, the existing pause and
        // explicit Resume own the retained prompt.
        let _ = self.persist_tx.send(PersistRequest::Fence(Box::new(fence)));
    }

    #[cfg(test)]
    pub(crate) fn start_human_queued_turn(
        &self,
        session_id: &str,
        explicit_resume: bool,
    ) -> Result<HumanPromptDrain> {
        self.start_human_queued_turn_with_selection(session_id, explicit_resume, None)
    }

    pub(crate) fn start_human_queued_turn_with_selection(
        &self,
        session_id: &str,
        explicit_resume: bool,
        selection: Option<&mut HumanResumeOwner>,
    ) -> Result<HumanPromptDrain> {
        self.start_human_queued_turn_owned(session_id, explicit_resume, selection, None)
    }

    pub(crate) fn start_human_queued_turn_owned(
        &self,
        session_id: &str,
        explicit_resume: bool,
        selection: Option<&mut HumanResumeOwner>,
        intake: Option<HumanIntakeGenerations>,
    ) -> Result<HumanPromptDrain> {
        self.start_human_queued_turn_owned_with_mode(
            session_id,
            explicit_resume,
            selection,
            intake,
            HumanPersistenceConfirmMode::Synchronous,
        )
    }

    pub(crate) fn start_human_queued_turn_owned_with_mode(
        &self,
        session_id: &str,
        explicit_resume: bool,
        mut selection: Option<&mut HumanResumeOwner>,
        intake: Option<HumanIntakeGenerations>,
        confirm_mode: HumanPersistenceConfirmMode,
    ) -> Result<HumanPromptDrain> {
        let selected = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_visible_session_index(session_id) else {
                return Ok(HumanPromptDrain::Absent);
            };
            let record = &inner.sessions[index];
            if intake.is_some_and(|owner| !owner.matches_operator_stop(record)) {
                return Ok(HumanPromptDrain::Held);
            }
            if selection
                .as_ref()
                .is_some_and(|owner| !owner.matches(record))
            {
                return Err(anyhow!(HumanPromptOwnerChanged));
            }
            let Some(position) = record.queued_prompts.iter().position(|queued| {
                selection
                    .as_ref()
                    .is_none_or(|owner| queued.pending_prompt.id == owner.queue.prompt_id)
                    && human_queue_entry_is_eligible(
                        &inner,
                        record,
                        queued,
                        &self.server_instance_id,
                    )
            }) else {
                return Ok(HumanPromptDrain::Absent);
            };
            let queued = &record.queued_prompts[position];
            if !human_position_may_start(&inner, record, position, explicit_resume) {
                return Ok(HumanPromptDrain::Absent);
            }
            if self.host_is_shutting_down()
                || human_start_is_held(&inner, index, queued, explicit_resume)
            {
                return Ok(HumanPromptDrain::Held);
            }
            (
                queued.pending_prompt.id.clone(),
                receipted_prompt_intent(queued),
            )
        };
        #[cfg(test)]
        if let Some(hook) = TEST_HUMAN_BEFORE_RUNTIME_RESET.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        let explicit_claude = explicit_resume && {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_visible_session_index(session_id)
                .is_some_and(|index| is_local_root_claude_locked(&inner, index))
        };
        if !explicit_claude {
            // Explicit local-root Claude launches run their own strict,
            // session-local declaration check below without mutating the shared
            // cache. Every other agent and non-explicit drain refreshes the
            // shared project declaration before runtime reset or launch so a
            // restarted session gets its Engram MCP config on its first turn.
            self.refresh_engram_project_declaration_for_session_off_lock(session_id);
            self.schedule_engram_context_nudge(session_id);
        }
        let mut rechecked_launch = false;
        let retry_after_deadline =
            matches!(confirm_mode, HumanPersistenceConfirmMode::AsyncBackground)
                || selection
                    .as_ref()
                    .is_none_or(|owner| owner.persistence_recovery.is_none());
        // Register the tracked settlement worker before committing any
        // provisional promotion so `persist_settlement_lifetime.stop_and_join()`
        // cannot return and take the final shutdown cut before either this
        // worker owns the promotion or rollback is committed.
        let async_worker_tx = if matches!(
            confirm_mode,
            HumanPersistenceConfirmMode::AsyncBackground
        ) {
            let (tx, rx) = std::sync::mpsc::sync_channel::<PendingHumanPromotionConfirmation>(1);
            let worker_state = self.clone();
            let worker_session_id = session_id.to_owned();
            match self.persist_settlement_lifetime.spawn(
                "human-prompt-promotion-confirm",
                move || {
                    if let Ok(payload) = rx.recv() {
                        worker_state.complete_async_human_promotion_persistence(
                            &worker_session_id,
                            payload,
                        );
                    }
                },
            ) {
                Ok(true) => Some(tx),
                Ok(false) => {
                    // Settlement is already stopped for shutdown: leave the
                    // queued prompt untouched and runnable without promoting.
                    return Ok(HumanPromptDrain::Held);
                }
                Err(error) => {
                    eprintln!(
                        "human prompt> session={session_id} could not start async promotion confirmation ({error}); prompt stays held"
                    );
                    return Ok(HumanPromptDrain::Held);
                }
            }
        } else {
            None
        };
        let (started, fence, unsent) = loop {
            if let Err(error) = self.prepare_dedicated_runtime_reset_for_human_off_lock(
                session_id,
                HumanResetTarget {
                    prompt_id: &selected.0,
                    intent: &selected.1,
                    explicit: explicit_resume,
                    intake,
                },
                selection.as_deref_mut(),
            ) {
                if error.downcast_ref::<HumanPromptOwnerChanged>().is_some() {
                    return Ok(HumanPromptDrain::Held);
                }
                return Err(error);
            }
            let engram_declaration = if explicit_resume {
                self.prepare_engram_declaration_for_claude_launch_off_lock(session_id)
            } else {
                None
            };
            #[cfg(test)]
            if let Some(hook) = TEST_HUMAN_BEFORE_PROMOTION.with(|slot| slot.borrow_mut().take()) {
                hook();
            }
            self.engram_host().turn_starting(session_id);
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_visible_session_index(session_id) else {
                return Ok(HumanPromptDrain::Absent);
            };
            let record = &inner.sessions[index];
            if intake.is_some_and(|owner| !owner.matches_operator_stop(record)) {
                return Ok(HumanPromptDrain::Held);
            }
            if selection
                .as_ref()
                .is_some_and(|owner| !owner.matches(record))
            {
                return Err(anyhow!(HumanPromptOwnerChanged));
            }
            let Some(position) = record.queued_prompts.iter().position(|queued| {
                queued.pending_prompt.id == selected.0
                    && receipted_prompt_intent(queued) == selected.1
                    && human_queue_entry_is_eligible(
                        &inner,
                        record,
                        queued,
                        &self.server_instance_id,
                    )
            }) else {
                // A retained unknown handoff or a choice without delivery
                // evidence owns no executable human turn. It must not hide
                // an independent ordinary head or old-operation recovery.
                return Ok(HumanPromptDrain::Absent);
            };
            // Ordinary FIFO remains intact. A separately retained control
            // owner may not strand the human envelope behind it.
            if !human_position_may_start(&inner, record, position, explicit_resume) {
                return Ok(HumanPromptDrain::Absent);
            }
            let queued = record.queued_prompts[position].clone();
            if self.host_is_shutting_down()
                || (matches!(confirm_mode, HumanPersistenceConfirmMode::AsyncBackground)
                    && self.persist_settlement_lifetime.is_stopped())
                || human_start_is_held(&inner, index, &queued, explicit_resume)
                || !ordinary_queue_entry_is_runnable(record, &queued)
            {
                return Ok(HumanPromptDrain::Held);
            }
            let mcp = if explicit_resume
                && is_local_root_claude_locked(&inner, index)
                && claude_runtime_needs_launch(record)
            {
                let Some(declaration) =
                    engram_declaration.filter(|_| !claude_reset_needs_off_lock_cleanup(record))
                else {
                    if rechecked_launch {
                        bail!("Claude runtime changed while preparing its launch. Resume to retry");
                    }
                    rechecked_launch = true;
                    continue;
                };
                declaration.runtime_config(&inner, session_id)?
            } else {
                engram_mcp_runtime_config_for_session_locked(&inner, session_id)
            };
            if !self.prompt_delivery_gate_locked(&mut inner, index, &queued.pending_prompt.id, true)
            {
                return Ok(HumanPromptDrain::Held);
            }
            let snapshot = inner.sessions[index].capture_queue_promotion_snapshot();
            let host_only = session_is_acceptance_evaluator_child_locked(&inner, session_id);
            // Place only this envelope at the promotion boundary. Every older
            // retained record returns to the same relative position afterwards.
            inner.sessions[index].queued_prompts.remove(position);
            inner.sessions[index]
                .queued_prompts
                .push_front(queued.clone());
            let read_only_git = session_is_read_only_delegation_child_locked(&inner, session_id);
            let project_environment = project_environment_for_session_locked(&inner, session_id);
            let expanded_prompt =
                worker_queued_followup_expanded_text(&inner, session_id, &queued.pending_prompt);
            let started = self.start_turn_on_record_with_environment(
                &mut inner.sessions[index],
                queued.pending_prompt.id.clone(),
                queued.pending_prompt.text.clone(),
                queued.attachments.clone(),
                expanded_prompt,
                None,
                mcp,
                host_only,
                project_environment,
                read_only_git,
            );
            let mut started = match started {
                Ok(started) => started,
                Err(error) => {
                    inner.sessions[index].queued_prompts.pop_front();
                    let record = &mut inner.sessions[index];
                    record.restore_queue_promotion(
                        snapshot,
                        queued.clone(),
                        &queued.pending_prompt.id,
                    );
                    sync_pending_prompts(record);
                    // A failed start may reset the runtime and change
                    // durable checks outside the queue snapshot.
                    inner.stamp_session_at_index(index);
                    return Err(anyhow!(error.message));
                }
            };
            let record = &mut inner.sessions[index];
            record.human_prompt_turn = Some(HumanPromptTurn {
                prompt_id: queued.pending_prompt.id.clone(),
                generation: record.active_turn_generation,
            });
            started
                .dispatch
                .set_human_prompt_id(queued.pending_prompt.id.clone());
            // Before any provider enqueue, persist an unknown-handoff marker.
            // A reload must never infer that the human prompt was not sent.
            record
                .queued_prompts
                .front_mut()
                .expect("selected human prompt")
                .engram_ordinary_handoff = true;
            mark_prompt_delivery_promoted(
                record,
                &queued,
                &mut started.dispatch,
                &queued.pending_prompt.id,
                &self.server_instance_id,
            );
            let promoted = record
                .queued_prompts
                .pop_front()
                .expect("selected human prompt");
            record.queued_prompts.insert(position, promoted);
            sync_pending_prompts(record);
            EngramHost::turn_started(&mut inner, index);
            inner.stamp_session_at_index(index);
            let revision = match self.commit_followup_prompt_locked_for_session(
                &mut inner,
                None,
                &queued.pending_prompt.id,
                false,
                Some(session_id),
            ) {
                Ok(revision) => revision,
                Err(error) => {
                    let record = &mut inner.sessions[index];
                    record.queued_prompts.remove(position);
                    record.restore_queue_promotion(
                        snapshot,
                        queued.clone(),
                        &queued.pending_prompt.id,
                    );
                    sync_pending_prompts(record);
                    inner.stamp_session_at_index(index);
                    let restore_error = self.persist_internal_locked(&inner).err();
                    self.publish_state_locked(&inner);
                    return Err(match restore_error {
                        Some(restore) => anyhow!(
                            "{error:#}; failed to persist restored human queue: {restore:#}"
                        ),
                        None => error,
                    });
                }
            };
            finish_engram_named_root_selection_locked(&mut inner, index);
            // Keep the sole unsent dispatch even if capture itself fails.
            let fence = human_prompt_persistence_fence(&inner, session_id);
            #[cfg(test)]
            let fence = if TEST_HUMAN_PROMOTION_CAPTURE_FAILURE.with(|flag| flag.replace(false)) {
                Err(ApiError::internal(
                    "scripted human promotion image capture failure",
                ))
            } else {
                fence
            };
            self.publish_started_turn_message_delta(&inner, revision, started.message_delta);
            let auto_recovery_pause_owned = selection
                .as_ref()
                .is_some_and(|owner| owner.persistence_recovery.is_some())
                .then(|| {
                    (snapshot.auto_dispatch_blocked
                        && !snapshot.operator_paused
                        && snapshot.queue_pause_reason.as_ref().is_some_and(|reason| {
                            reason.cause == QueuePauseCause::HumanStartFailed
                        }))
                    .then_some(snapshot.pause_epoch)
                })
                .flatten();
            let unsent = UnsentHumanPromotion::capture(&inner.sessions[index], snapshot, &queued)
                .map(|unsent| unsent.with_auto_recovery_pause_owned(auto_recovery_pause_owned));
            break (
                StartedQueuedTurn {
                    dispatch: started.dispatch,
                    queued,
                    is_named_root_continuation: false,
                },
                fence,
                unsent,
            );
        };
        #[cfg(test)]
        run_test_human_after_promotion_commit_hook(self, session_id);
        let shutdown_active =
            || self.host_is_shutting_down() || self.persist_settlement_lifetime.is_stopped();
        match confirm_mode {
            HumanPersistenceConfirmMode::Synchronous => {
                let confirmation = fence
                    .map_err(HumanPromptPersistenceFailure::Local)
                    .and_then(|fence| self.confirm_human_prompt_persistence_typed(fence));
                if let Err(error) = confirmation {
                    return self.settle_human_promotion_persistence_failure(
                        session_id,
                        &started,
                        unsent,
                        retry_after_deadline,
                        error,
                        false,
                    );
                }
                Ok(HumanPromptDrain::Started(started))
            }
            HumanPersistenceConfirmMode::AsyncBackground => {
                let async_worker_tx =
                    async_worker_tx.expect("async background mode spawns worker before promotion");
                match fence {
                    Ok(None) => {
                        if shutdown_active() {
                            self.hold_or_retain_unsent_human_for_shutdown(
                                session_id, &started, unsent,
                            );
                            return Ok(HumanPromptDrain::Held);
                        }
                        Ok(HumanPromptDrain::Started(started))
                    }
                    Err(error) => {
                        if shutdown_active() {
                            self.hold_or_retain_unsent_human_for_shutdown(
                                session_id, &started, unsent,
                            );
                            return Ok(HumanPromptDrain::Held);
                        }
                        self.settle_human_promotion_persistence_failure(
                            session_id,
                            &started,
                            unsent,
                            retry_after_deadline,
                            HumanPromptPersistenceFailure::Local(error),
                            true,
                        )
                    }
                    Ok(Some(image)) => {
                        if shutdown_active() {
                            self.hold_or_retain_unsent_human_for_shutdown(
                                session_id, &started, unsent,
                            );
                            return Ok(HumanPromptDrain::Held);
                        }
                        let clock = self.engram_budget_clock();
                        let deadline = clock.now() + HUMAN_PROMPT_PERSISTENCE_BUDGET;
                        let (persist_fence, waiter) = PersistFence::new_with_clock(
                            PersistFenceTarget::HumanPromptRow {
                                session_id: image.session_id.clone(),
                                minimum: image.minimum.clone(),
                            },
                            deadline,
                            clock,
                        );
                        if self
                            .persist_tx
                            .send(PersistRequest::Fence(Box::new(persist_fence)))
                            .is_err()
                        {
                            if shutdown_active() {
                                self.hold_or_retain_unsent_human_for_shutdown(
                                    session_id, &started, unsent,
                                );
                                return Ok(HumanPromptDrain::Held);
                            }
                            return match self.confirm_human_prompt_persistence_disconnected(&image)
                            {
                                Ok(()) => Ok(HumanPromptDrain::Started(started)),
                                Err(error) => self.settle_human_promotion_persistence_failure(
                                    session_id,
                                    &started,
                                    unsent,
                                    retry_after_deadline,
                                    error,
                                    true,
                                ),
                            };
                        }
                        let payload = PendingHumanPromotionConfirmation {
                            started,
                            unsent,
                            retry_after_deadline,
                            image,
                            waiter,
                            deadline,
                        };
                        if let Err(std::sync::mpsc::SendError(payload)) =
                            async_worker_tx.send(payload)
                        {
                            payload.waiter.abandon();
                            if shutdown_active() {
                                self.hold_or_retain_unsent_human_for_shutdown(
                                    session_id,
                                    &payload.started,
                                    payload.unsent,
                                );
                            } else if !payload.unsent.is_some_and(|unsent| {
                                self.retain_unsent_human_promotion_with_preview(
                                    session_id,
                                    &payload.started,
                                    unsent,
                                    false,
                                    "Could not hand off human prompt persistence confirmation. Resume the queued prompt.",
                                )
                            }) {
                                let _ = self.settle_human_promotion_persistence_failure(
                                    session_id,
                                    &payload.started,
                                    None,
                                    false,
                                    HumanPromptPersistenceFailure::Local(ApiError::internal(
                                        "could not hand off human prompt persistence confirmation worker",
                                    )),
                                    true,
                                );
                            }
                            eprintln!(
                                "human prompt> session={session_id} could not hand off async promotion confirmation; prompt stays held"
                            );
                        }
                        Ok(HumanPromptDrain::Held)
                    }
                }
            }
        }
    }

    fn complete_async_human_promotion_persistence(
        &self,
        session_id: &str,
        pending: PendingHumanPromotionConfirmation,
    ) {
        let result = pending
            .waiter
            .wait_until(pending.deadline)
            .unwrap_or(Err(PersistFenceError::Deadline));
        if matches!(result, Err(PersistFenceError::Deadline)) {
            eprintln!(
                "human prompt> session={} row cut={} persistence acknowledgement deadline: {}",
                pending.image.session_id,
                pending.image.minimum.mutation_stamp,
                pending.waiter.progress().describe(),
            );
        }
        let shutdown_active =
            || self.host_is_shutting_down() || self.persist_settlement_lifetime.is_stopped();
        if shutdown_active() {
            self.hold_or_retain_unsent_human_for_shutdown(
                session_id,
                &pending.started,
                pending.unsent,
            );
            return;
        }
        match result {
            Ok(()) => {
                let runtime_token = pending.started.dispatch.runtime_token().clone();
                let active_turn_generation = pending.started.dispatch.active_turn_generation();
                let queued = pending.started.queued.clone();
                let outcome = self.deliver_queued_turn_dispatch_now(pending.started);
                if matches!(outcome, TurnDispatchDeliveryOutcome::Held { error: None })
                    && shutdown_active()
                {
                    if let Some(unsent) = pending.unsent {
                        let _ = self.retain_unsent_human_promotion_for_shutdown(
                            session_id,
                            &runtime_token,
                            active_turn_generation,
                            &queued,
                            unsent,
                        );
                    }
                    return;
                }
                if let Err(error) =
                    outcome.into_background_result("async human prompt persistence confirmation")
                {
                    eprintln!(
                        "human prompt> session={session_id} delivery failed after async persistence confirmation: {}",
                        error.message
                    );
                }
            }
            Err(error) => {
                let _ = self.settle_human_promotion_persistence_failure(
                    session_id,
                    &pending.started,
                    pending.unsent,
                    pending.retry_after_deadline,
                    HumanPromptPersistenceFailure::Acknowledgement(error),
                    true,
                );
            }
        }
    }

    fn hold_or_retain_unsent_human_for_shutdown(
        &self,
        session_id: &str,
        started: &StartedQueuedTurn,
        unsent: Option<UnsentHumanPromotion>,
    ) {
        if unsent.is_some_and(|unsent| {
            self.retain_unsent_human_promotion_for_shutdown(
                session_id,
                started.dispatch.runtime_token(),
                started.dispatch.active_turn_generation(),
                &started.queued,
                unsent,
            )
        }) {
            return;
        }
        self.hold_unsent_dispatch_for_shutdown(&started.dispatch);
    }

    fn settle_human_promotion_persistence_failure(
        &self,
        session_id: &str,
        started: &StartedQueuedTurn,
        unsent: Option<UnsentHumanPromotion>,
        retry_after_deadline: bool,
        error: HumanPromptPersistenceFailure,
        isolate_caller: bool,
    ) -> Result<HumanPromptDrain> {
        let recoverable_preview = match &error {
            HumanPromptPersistenceFailure::Acknowledgement(PersistFenceError::Deadline) => {
                Some("Persistence acknowledgement missed its deadline. Resume the queued prompt.")
            }
            HumanPromptPersistenceFailure::Acknowledgement(PersistFenceError::WriteFailed(_))
                if isolate_caller =>
            {
                Some("Persistence write failed before sending. Resume the queued prompt.")
            }
            _ => None,
        };
        if let Some(preview) = recoverable_preview {
            if unsent.is_some_and(|unsent| {
                self.retain_unsent_human_promotion_with_preview(
                    session_id,
                    started,
                    unsent,
                    retry_after_deadline,
                    preview,
                )
            }) {
                return Ok(HumanPromptDrain::Held);
            }
        }
        let deadline = matches!(
            error,
            HumanPromptPersistenceFailure::Acknowledgement(PersistFenceError::Deadline)
        );
        let error = error.into_api_error();
        // This stack still owns dispatch; it has never reached a provider.
        // Use the existing exact runtime/generation terminal owner so a
        // late ACK cannot strand Active or terminalize a successor. The
        // conservative queue marker is retained.
        let settlement = self.fail_rejected_turn_delivery(
            session_id,
            started.dispatch.runtime_token(),
            started.dispatch.active_turn_generation(),
            &error.message,
        );
        // Rejected-delivery terminalization deliberately leaves receipt
        // settlement to its sole unsent dispatch owner, as delivery does.
        self.note_prompt_handoff_outcome(
            session_id,
            Some(started.dispatch.active_turn_generation()),
            PromptDeliveryOutcome::Rejected(error.message.clone()),
            None,
        );
        if deadline || isolate_caller {
            // The event reader can keep handling other turns even when
            // this owner could only use conservative terminalization.
            if let Err(settlement) = settlement {
                eprintln!(
                    "human prompt> session={session_id} failed to record the unsent turn after persistence failure ({}): {settlement:#}",
                    error.message
                );
            } else if !deadline {
                eprintln!(
                    "human prompt> session={session_id} isolated persistence failure on background drain: {}",
                    error.message
                );
            }
            return Ok(HumanPromptDrain::Held);
        }
        Err(match settlement {
            Ok(_) => anyhow!(error.message),
            Err(settlement) => anyhow!(
                "{}; failed to record unsent human turn: {settlement:#}",
                error.message
            ),
        })
    }

    #[cfg(test)]
    pub(crate) fn retain_unsent_human_promotion(
        &self,
        session_id: &str,
        started: &StartedQueuedTurn,
        unsent: UnsentHumanPromotion,
        retry: bool,
    ) -> bool {
        self.retain_unsent_human_promotion_with_preview(
            session_id,
            started,
            unsent,
            retry,
            "Persistence acknowledgement missed its deadline. Resume the queued prompt.",
        )
    }

    fn retain_unsent_human_promotion_with_preview(
        &self,
        session_id: &str,
        started: &StartedQueuedTurn,
        unsent: UnsentHumanPromotion,
        retry: bool,
        preview: &str,
    ) -> bool {
        let prompt_id = &started.queued.pending_prompt.id;
        #[cfg(test)]
        run_test_human_before_failure_settlement_lock_hook(self, session_id);
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner
            .find_visible_session_index(session_id)
            .filter(|index| unsent.matches(&inner.sessions[*index], &started.dispatch))
        else {
            return false;
        };
        // Re-check shutdown under the state lock so a shutdown published while
        // waiting for the lock rolls back cleanly instead of writing a
        // HumanStartFailed pause into the final SQLite cut.
        let shutdown_active =
            self.host_is_shutting_down() || self.persist_settlement_lifetime.is_stopped();
        Self::restore_unsent_human_promotion_locked(
            &mut inner,
            index,
            started.dispatch.active_turn_generation(),
            &started.queued,
            unsent,
            (!shutdown_active).then_some(preview),
        );
        if let Err(error) = self.commit_session_locked(&mut inner, session_id) {
            self.publish_state_locked(&inner);
            eprintln!(
                "human prompt> session={session_id} prompt={prompt_id} unsent promotion restored in memory: {error:#}"
            );
            return true;
        }
        let recovery = (!shutdown_active && retry)
            .then(|| Self::human_persistence_recovery(&inner.sessions[index], prompt_id))
            .flatten();
        drop(inner);
        if let Some((owner, minimum)) = recovery {
            self.retry_human_after_persistence_deadline(session_id, owner, minimum);
        }
        true
    }

    fn retain_unsent_human_promotion_for_shutdown(
        &self,
        session_id: &str,
        runtime_token: &RuntimeToken,
        active_turn_generation: u64,
        queued: &QueuedPromptRecord,
        unsent: UnsentHumanPromotion,
    ) -> bool {
        let prompt_id = &queued.pending_prompt.id;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner
            .find_visible_session_index(session_id)
            .filter(|index| {
                unsent.matches_identity(
                    &inner.sessions[*index],
                    runtime_token,
                    active_turn_generation,
                )
            })
        else {
            return false;
        };
        Self::restore_unsent_human_promotion_locked(
            &mut inner,
            index,
            active_turn_generation,
            queued,
            unsent,
            None,
        );
        if let Err(error) = self.commit_session_locked(&mut inner, session_id) {
            self.publish_state_locked(&inner);
            eprintln!(
                "human prompt> session={session_id} prompt={prompt_id} shutdown rollback restored in memory: {error:#}"
            );
        }
        true
    }

    fn restore_unsent_human_promotion_locked(
        inner: &mut StateInner,
        index: usize,
        active_turn_generation: u64,
        queued: &QueuedPromptRecord,
        unsent: UnsentHumanPromotion,
        error_preview: Option<&str>,
    ) {
        let prompt_id = &queued.pending_prompt.id;
        let record = &mut inner.sessions[index];
        let mut snapshot = unsent.snapshot;
        // Keep unrelated appends and current authority. The selected Human
        // entry had no write-ahead receipt before or during its promotion.
        snapshot.queued_prompt_durability_holds =
            std::mem::take(&mut record.queued_prompt_durability_holds);
        snapshot.prompt_deliveries = std::mem::take(&mut record.prompt_deliveries);
        snapshot.work_binding = record.engram.work_binding.take();
        snapshot.unheld_work_binding = record.engram.unheld_work_binding.take();
        snapshot.named_root = record.engram.named_root.take();
        snapshot.pending_naming_selection = record.engram.pending_naming_selection.take();
        snapshot.restart_recovery = record.restart_recovery.take();
        let body_sequence = record.body_sequence.clone();
        let pause_epoch = record.auto_dispatch_pause_epoch;
        let live_operator_paused = record.engram.operator_paused;
        let auto_recovery_pause_owned = unsent.auto_recovery_pause_owned;
        let previous_root = record
            .engram
            .observed_source_root()
            .map(|source| source.root.clone());
        record.restore_queue_promotion(snapshot, queued.clone(), prompt_id);
        // The earlier Active state was already published. Never recycle its
        // generation or the transcript sequence consumed by its message.
        record.active_turn_generation = active_turn_generation;
        record.provider_handoff_observations.prepared = None;
        record.body_sequence = body_sequence;
        record.body_sequence.replacement_pending = true;
        record.auto_dispatch_pause_epoch = pause_epoch;
        if let Some(preview) = error_preview {
            record.pause_auto_dispatch(QueuePauseReason::now(QueuePauseCause::HumanStartFailed));
            record.session.status = SessionStatus::Error;
            record.session.preview = preview.to_owned();
        } else if auto_recovery_pause_owned.is_some_and(|owned_epoch| {
            !live_operator_paused
                && pause_epoch == owned_epoch
                && !record.engram.operator_paused
                && record.orchestrator_auto_dispatch_blocked
                && record
                    .queue_pause_reason
                    .as_ref()
                    .is_some_and(|reason| reason.cause == QueuePauseCause::HumanStartFailed)
        }) {
            // Automatic recovery already consumed its wake; shutdown rollback
            // releases only that owned persistence-failure pause so the
            // confirmed-unsent prompt reloads runnable without manual Resume.
            record.set_auto_dispatch_blocked(false);
            if record.session.status == SessionStatus::Error {
                record.session.status = SessionStatus::Idle;
            }
            record.session.preview = make_preview(&queued.pending_prompt.text);
        } else if record.session.status == SessionStatus::Active {
            record.session.status = SessionStatus::Idle;
        }
        // The watcher may have installed the provisional turn's root while
        // we waited for persistence outside the state lock.
        let restored_root = inner.sessions[index]
            .engram
            .observed_source_root()
            .map(|source| &source.root);
        if previous_root.as_ref() != restored_root {
            if let Some(root) = restored_root {
                inner.note_workspace_watch_root(std::path::Path::new(root));
            } else {
                inner.invalidate_workspace_watch_roots();
            }
        }
        // The writer may already have committed the earlier composer history.
        // Mark the rollback as a new history write past that watermark.
        if let Some(stamp) = inner.stamp_session_at_index(index) {
            inner.sessions[index].prompt_history_mutation_stamp = stamp;
        }
    }
}

pub(crate) struct HumanPromptPersistenceImage {
    pub(crate) session_id: String,
    pub(crate) minimum: PersistSessionWriteStamp,
}

enum HumanPromptPersistenceFailure {
    Local(ApiError),
    Acknowledgement(PersistFenceError),
}

impl HumanPromptPersistenceFailure {
    fn into_api_error(self) -> ApiError {
        match self {
            Self::Local(error) => error,
            Self::Acknowledgement(error) => ApiError::internal(format!(
                "human prompt persistence acknowledgement failed: {error:?}"
            )),
        }
    }
}

pub(crate) fn human_prompt_persistence_fence(
    inner: &StateInner,
    session_id: &str,
) -> Result<Option<HumanPromptPersistenceImage>, ApiError> {
    if engram_project_for_session_locked(inner, session_id)
        .filter(|project| project.engram.is_some())
        .is_none()
    {
        return Ok(None);
    }
    let record = inner
        .find_session_index(session_id)
        .map(|index| &inner.sessions[index])
        .ok_or_else(|| ApiError::not_found("session not found"))?;
    Ok(Some(HumanPromptPersistenceImage {
        session_id: session_id.to_owned(),
        minimum: PersistSessionWriteStamp::capture(record),
    }))
}
impl AppState {
    pub(crate) fn confirm_human_prompt_persistence(
        &self,
        image: Option<HumanPromptPersistenceImage>,
    ) -> Result<(), ApiError> {
        self.confirm_human_prompt_persistence_typed(image)
            .map_err(HumanPromptPersistenceFailure::into_api_error)
    }

    fn confirm_human_prompt_persistence_typed(
        &self,
        image: Option<HumanPromptPersistenceImage>,
    ) -> Result<(), HumanPromptPersistenceFailure> {
        let Some(image) = image else {
            return Ok(());
        };
        let clock = self.engram_budget_clock();
        let deadline = clock.now() + HUMAN_PROMPT_PERSISTENCE_BUDGET;
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::HumanPromptRow {
                session_id: image.session_id.clone(),
                minimum: image.minimum.clone(),
            },
            deadline,
            clock,
        );
        if self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_err()
        {
            return self.confirm_human_prompt_persistence_disconnected(&image);
        }
        let result = waiter
            .wait_until(deadline)
            .unwrap_or(Err(PersistFenceError::Deadline));
        if matches!(result, Err(PersistFenceError::Deadline)) {
            eprintln!(
                "human prompt> session={} row cut={} persistence acknowledgement deadline: {}",
                image.session_id,
                image.minimum.mutation_stamp,
                waiter.progress().describe(),
            );
        }
        result.map_err(HumanPromptPersistenceFailure::Acknowledgement)
    }

    fn confirm_human_prompt_persistence_disconnected(
        &self,
        image: &HumanPromptPersistenceImage,
    ) -> Result<(), HumanPromptPersistenceFailure> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let record = inner
            .find_session_index(&image.session_id)
            .map(|index| &inner.sessions[index])
            .ok_or_else(|| {
                HumanPromptPersistenceFailure::Local(ApiError::not_found("session not found"))
            })?;
        if !PersistSessionWriteStamp::capture(record).covers(&image.minimum) {
            return Err(HumanPromptPersistenceFailure::Local(ApiError::conflict(
                "human prompt row incarnation changed before persistence acknowledgement",
            )));
        }
        // This synchronous own-row commit proves the captured cut or its
        // successor, including cancellation. A sibling cannot ACK it.
        self.persist_session_internal_locked(&inner, &image.session_id)
            .map_err(|error| {
                HumanPromptPersistenceFailure::Local(ApiError::internal(format!(
                    "human prompt persistence failed: {error:#}"
                )))
            })?;
        Ok(())
    }
}
