/*
HTTP handler layer
Request flow:
axum route
  -> parse path/query/json
  -> run_blocking_api(...)
  -> AppState method
  -> optional runtime or remote dispatch
  -> JSON response or SSE payload
This file stays intentionally thin. Transport details live here, durable state
changes live in state/, runtime process logic lives in runtime/, and the
turn normalization layer lives in turns.rs.
*/

// Children, each a group of handlers with its own header:
// - files: file read and write, directory listing, agent-command discovery
// - git: the session-workdir git routes
// - sse: the state event stream and its payload types
// They were src/api_files.rs, src/api_git.rs and src/api_sse.rs.
mod files;
mod git;
mod sse;

// One test, compiled on Unix only, calls this.
#[cfg(all(test, unix))]
pub(crate) use files::read_agent_command_file;
#[cfg(test)]
pub(crate) use files::{
    MAX_AGENT_COMMAND_FILE_BYTES, parse_agent_command_delegation_mode,
    parse_agent_command_resolver_metadata, strip_markdown_frontmatter,
};
pub(crate) use files::{
    list_agent_commands, read_agent_command_resolver_metadata, read_claude_agent_commands,
    read_directory, read_file, resolve_agent_command, search_instructions, write_file,
};
pub(crate) use git::{
    apply_git_file_action, commit_git_changes, push_git_changes, read_git_diff, read_git_status,
    sync_git_changes,
};
#[cfg(test)]
pub(crate) use git::{ensure_git_path_write_allowed, ensure_git_repo_root_write_allowed};
pub(crate) use sse::{
    FileChangeSummaryEntry, StateEventPayload, WorkspaceFileChangeEvent, WorkspaceFileChangeKind,
    WorkspaceFilesChangedEvent, request_full_state, stable_text_hash, state_events,
    workspace_files_covering_invalidation,
};
#[cfg(test)]
pub(crate) use sse::{
    LegacyStateSubscriber, NativeOnlyStateSubscriber, empty_state_events_response,
    fallback_state_events_payload, request_state_diff_base, state_events_stream,
    state_snapshot_payload_for_sse,
};

use crate::acceptance::check_named_root_continuation_handoff_locked;
use crate::acp::set_acp_turn_active;
use crate::engram::named_root::{
    acknowledge_engram_root_retirements_locked, engram_turn_root_capture_explained_locked,
};
use crate::engram::readiness::{EngramReadinessLimiter, acquire_engram_readiness};
use crate::engram::source::{
    acknowledge_engram_source_root_notices_locked, refresh_engram_source_root_notices_locked,
    refresh_engram_source_root_prompt_locked,
};
use crate::engram::turn_checks::EngramHost;
use crate::engram::unadmitted::mark_runtime_observation_source_uncertain;
use crate::federation::executor::{
    FederationExecutorHandoffIdentity, federation_executor_target_locked,
};
use crate::git::{
    load_git_status_for_repo_root, normalize_git_workdir_path, resolve_git_repo_root,
};
use crate::mailboxes::mailbox_api_error;
use crate::output::encoding::{
    Json, ResponseMutationOutcome, encode_json_bounded, json_output_response, output_budget_bytes,
    output_encoding_api_error_at,
};
use crate::output::size::OutputSizeRevision;
use crate::paths::pick_project_root_path;
use crate::prompt_queue::DeferredTurnHandoff;
use crate::prompt_queue::RuntimeRetrySlot;
use crate::prompt_queue::session_resource_reset_in_progress;
use crate::prompt_queue::{
    PromptDeliveryDisposition, PromptDeliveryOutcome, observe_provider_handoff,
};
use crate::prompt_queue::{explicit_human_request, human_prompt_handoff_allowed};
use crate::remote::{
    remote_register_script, run_remote_ssh_script, upgrade_remote_ssh, validate_remote_id_value,
};
use crate::runtime::{
    AcpRuntimeCommand, ClaudeRuntimeCommand, CodexRuntimeCommand, DispatchTurnResult,
    MailboxNotificationDelivery, TurnDispatch,
};
use crate::session::{DeferredStopCallback, RuntimeToken};
use crate::state::{
    AppState, SESSION_HISTORY_PAGE_MAX_MESSAGES, SESSION_TAIL_DEFAULT_MESSAGES,
    SESSION_TAIL_HYDRATION_MAX_MESSAGES,
};
use crate::test_run::TypedTestLaunchTurn;
use crate::turn::CodexServiceTierPreparation;
use crate::turns::{LOCAL_REMOTE_ID, RemoteConfig};
use crate::wire::{
    Agent, ApiError, ApprovalDecision, ApprovalRequest, CodexAppRequestSubmissionRequest,
    CodexMcpServersResponse, CodexThreadRollbackRequest, ConversationMarkerResponse,
    ConversationMarkersResponse, CreateConversationMarkerRequest, CreateDelegationRequest,
    CreateDelegationWaitRequest, CreateProjectRequest, CreateProjectResponse, CreateSessionRequest,
    CreateSessionResponse, DelegationListResponse, DelegationResponse, DelegationResultOutputQuery,
    DelegationResultOutputResponse, DelegationResultResponse, DelegationResultSelection,
    DelegationStatus, DelegationStatusResponse, DelegationTurnDeliveryState,
    DelegationWaitResponse, DeleteConversationMarkerResponse, ExplicitPromptOrigin,
    FollowupDelegationRequest, GitStatusResponse, HealthResponse, McpElicitationSubmissionRequest,
    PROJECT_DIGESTS_ENABLED, PatchWorkspaceLabelRequest, PickProjectRootResponse, Project,
    ProjectActionId, ProjectApprovalTarget, ProjectDigestInputs, ProjectDigestResponse,
    ProjectDigestSession, ProjectDigestSummary, PutWorkspaceLayoutRequest, RemoteActionResponse,
    RemoteRegisterRequest, ResumeQueueRequest, SendMessageRequest, SendMessageRouteRequest,
    SessionStatus, StateResponse, UpdateAppSettingsRequest, UpdateConversationMarkerRequest,
    UpdateEngramHostSettingsRequest, UpdateProjectEngramSettingsRequest,
    UpdateSessionSettingsRequest, UserInputSubmissionRequest, VerifyProjectEngramSettingsResponse,
    WorkspaceLayoutResponse, WorkspaceLayoutsResponse, active_project_status_text,
    build_project_deep_link, find_latest_project_pending_approval,
    find_latest_project_pending_nonapproval_interaction, latest_project_progress_summary,
    normalize_project_text, project_digest_session_from_record, select_project_done_summary,
};
use anyhow::Result;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

/// Returns a stable content identity for source-editor conflict detection.
pub(crate) fn file_content_hash(content: &[u8]) -> String {
    let digest = Sha256::digest(content);
    format!("sha256:{digest:x}")
}

/// Converts filesystem modified time to JavaScript-friendly milliseconds.
pub(crate) fn file_metadata_mtime_ms(metadata: &fs::Metadata) -> Option<u64> {
    let millis = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis();
    Some(millis.min(u128::from(u64::MAX)) as u64)
}

#[cfg(test)]
pub(crate) fn record_rejected_turn_dispatch(
    state: &AppState,
    session_id: &str,
    error_message: &str,
    mailbox_notification: Option<&MailboxNotificationDelivery>,
    runtime_token: &RuntimeToken,
    active_turn_generation: u64,
) -> bool {
    record_rejected_turn_dispatch_with_federation(
        state,
        session_id,
        error_message,
        mailbox_notification,
        runtime_token,
        active_turn_generation,
        None,
    )
}

fn record_rejected_turn_dispatch_with_federation(
    state: &AppState,
    session_id: &str,
    error_message: &str,
    mailbox_notification: Option<&MailboxNotificationDelivery>,
    runtime_token: &RuntimeToken,
    active_turn_generation: u64,
    federation_identity: Option<&FederationExecutorHandoffIdentity>,
) -> bool {
    let failure = state.fail_rejected_turn_delivery_with_federation(
        session_id,
        runtime_token,
        active_turn_generation,
        error_message,
        federation_identity,
    );
    match failure {
        Ok(true) => {}
        Ok(false) => return false,
        Err(error) => {
            eprintln!("turn dispatch> failed recording rejection for `{session_id}`: {error:#}")
        }
    }
    if let Some(notification) = mailbox_notification {
        if let Err(err) = state.requeue_mailbox_notification_with_rejection(notification, true) {
            eprintln!(
                "mailbox> failed restoring rejected wake for `{}` / `{}`: {err:#}",
                notification.session_id, notification.mailbox_id
            );
        }
    }
    true
}

#[derive(Debug)]
pub(crate) enum TurnDispatchDeliveryOutcome {
    Delivered,
    Scheduled,
    Held { error: Option<ApiError> },
    Superseded,
    Rejected(ApiError),
}

impl TurnDispatchDeliveryOutcome {
    fn into_intake_result(
        self,
        state: &AppState,
        session_id: &str,
        accepted_prompt_id: Option<&str>,
    ) -> Result<(), ApiError> {
        match (self.into_public_result(), accepted_prompt_id) {
            (Err(error), Some(prompt_id)) => {
                state.retain_accepted_human_start_failure(session_id, prompt_id, &error.message);
                Ok(())
            }
            (result, _) => result,
        }
    }

    pub(crate) fn into_public_result(self) -> Result<(), ApiError> {
        match self {
            Self::Delivered | Self::Scheduled | Self::Held { error: None } | Self::Superseded => {
                Ok(())
            }
            Self::Held { error: Some(error) } | Self::Rejected(error) => Err(error),
        }
    }

    pub(crate) fn into_background_result(self, context: &str) -> Result<(), ApiError> {
        match self {
            Self::Rejected(error) => Err(error),
            Self::Held { error: Some(error) } => {
                eprintln!(
                    "{context}> dispatch held after persistence uncertainty: {}",
                    error.message
                );
                Ok(())
            }
            Self::Delivered | Self::Scheduled | Self::Held { error: None } | Self::Superseded => {
                Ok(())
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn expect(self, message: &str) {
        self.into_public_result().expect(message);
    }

    #[cfg(test)]
    pub(crate) fn unwrap(self) {
        self.into_public_result().unwrap();
    }

    #[cfg(test)]
    pub(crate) fn expect_err(self, message: &str) -> ApiError {
        self.into_public_result().expect_err(message)
    }

    #[cfg(test)]
    pub(crate) fn is_err(&self) -> bool {
        matches!(self, Self::Held { error: Some(_) } | Self::Rejected(_))
    }
}

/// Keeps transport readers free to route replies needed by Fast discovery.
pub(crate) fn deliver_turn_dispatch(
    state: &AppState,
    dispatch: TurnDispatch,
) -> TurnDispatchDeliveryOutcome {
    deliver_turn_dispatch_holding(state, dispatch, None)
}

/// `deliver_turn_dispatch` for an automatic retry attempt: `held`, the
/// attempt's place under the host-wide retry cap, stays taken until the
/// delivery's provider handoff settles, on the Fast discovery worker when
/// delivery moves there, so no later attempt takes it while this one runs.
fn deliver_turn_dispatch_holding(
    state: &AppState,
    dispatch: TurnDispatch,
    held: Option<RuntimeRetrySlot>,
) -> TurnDispatchDeliveryOutcome {
    if state.host_is_shutting_down() {
        return deliver_turn_dispatch_now(state, dispatch);
    }
    if matches!(
        &dispatch,
        TurnDispatch::PersistentCodex {
            service_tier: Err(_),
            ..
        }
    ) {
        let worker_state = state.clone();
        let session_id = dispatch.session_id().to_owned();
        let runtime_token = dispatch.runtime_token().clone();
        let generation = dispatch.active_turn_generation();
        let notification = dispatch.mailbox_notification().cloned();
        let federation = dispatch.federation_handoff().cloned();
        // Completion callbacks run on the shared stdout reader. Waiting there
        // for model/list would prevent that same reader from routing its reply.
        // Only unresolved Fast needs a worker; ready tiers retain direct delivery.
        if let Err(err) = std::thread::Builder::new()
            .name("codex-fast-dispatch".to_owned())
            .spawn(move || {
                let _held = held;
                match deliver_turn_dispatch_now(&worker_state, dispatch) {
                    TurnDispatchDeliveryOutcome::Held { error: Some(error) } => {
                        eprintln!("Codex Fast dispatch held> {}", error.message);
                    }
                    TurnDispatchDeliveryOutcome::Rejected(error) => {
                        // The delivery path records the guarded session error.
                        // Do not escalate a destination failure to the reader.
                        eprintln!("Codex Fast dispatch> {}", error.message);
                    }
                    TurnDispatchDeliveryOutcome::Delivered
                    | TurnDispatchDeliveryOutcome::Scheduled
                    | TurnDispatchDeliveryOutcome::Held { error: None }
                    | TurnDispatchDeliveryOutcome::Superseded => {}
                }
            })
        {
            let detail = format!("failed to start Codex Fast discovery worker: {err}");
            let rejected = record_rejected_turn_dispatch_with_federation(
                state,
                &session_id,
                &detail,
                notification.as_ref(),
                &runtime_token,
                generation,
                federation.as_ref(),
            );
            // Never handed to the runtime; noted after the rejection settled
            // the queue, as for any rejected dispatch (prompt_delivery.rs).
            state.note_prompt_handoff_outcome(
                &session_id,
                Some(generation),
                PromptDeliveryOutcome::Rejected(detail.clone()),
                federation.as_ref(),
            );
            state.settle_in_flight_boot_workflow_retry(&session_id, generation, rejected);
            return if rejected {
                TurnDispatchDeliveryOutcome::Rejected(ApiError::internal(detail))
            } else {
                TurnDispatchDeliveryOutcome::Superseded
            };
        }
        return TurnDispatchDeliveryOutcome::Scheduled;
    }
    let outcome = deliver_turn_dispatch_now(state, dispatch);
    drop(held);
    outcome
}

/// Performs delivery on the caller for ready commands, or on the Fast worker.
/// A dispatch may leave a delegation child held, start the attempt it was
/// queued for, or release a hold; the delegation's attempt state follows
/// whatever it left (a no-op for a session that is not a delegation child).
pub(crate) fn deliver_turn_dispatch_now(
    state: &AppState,
    dispatch: TurnDispatch,
) -> TurnDispatchDeliveryOutcome {
    if state.host_is_shutting_down() {
        state.hold_unsent_dispatch_for_shutdown(&dispatch);
        state.settle_in_flight_boot_workflow_retry(
            dispatch.session_id(),
            dispatch.active_turn_generation(),
            false,
        );
        return TurnDispatchDeliveryOutcome::Held { error: None };
    }
    let session_id = dispatch.session_id().to_owned();
    let active_turn_generation = dispatch.active_turn_generation();
    let federation = dispatch.federation_handoff().cloned();
    let outcome = deliver_prepared_turn_dispatch_now(state, dispatch);
    // A dispatch rejected or superseded before its channel send never
    // reached the runtime: a receipted prompt's delivery records that. Every
    // other outcome leaves it handing off until the runtime acknowledges it
    // (prompt_delivery.rs).
    match &outcome {
        TurnDispatchDeliveryOutcome::Rejected(error) => {
            state.note_prompt_handoff_outcome(
                &session_id,
                Some(active_turn_generation),
                PromptDeliveryOutcome::Rejected(error.message.clone()),
                federation.as_ref(),
            );
            state.settle_in_flight_boot_workflow_retry(&session_id, active_turn_generation, true);
        }
        TurnDispatchDeliveryOutcome::Superseded => {
            state.note_prompt_handoff_outcome(
                &session_id,
                Some(active_turn_generation),
                PromptDeliveryOutcome::Rejected(
                    "the dispatch was superseded before it reached the runtime".to_owned(),
                ),
                federation.as_ref(),
            );
            state.settle_in_flight_boot_workflow_retry(&session_id, active_turn_generation, false);
        }
        TurnDispatchDeliveryOutcome::Delivered | TurnDispatchDeliveryOutcome::Held { .. } => {
            state.settle_in_flight_boot_workflow_retry(&session_id, active_turn_generation, false);
        }
        TurnDispatchDeliveryOutcome::Scheduled => {}
    }
    state.sync_delegation_attempt_for_child_session(&session_id);
    outcome
}

/// A dispatch held before its provider hand-off and then dropped (parked for
/// a retry, held for recovery, or held by unknown persistence) sent nothing:
/// a receipted head it promoted returns to pending through the ordinary
/// still-queued outcome (prompt_delivery.rs). A parked dispatch that is itself
/// delivered later keeps its hand-off.
pub(crate) fn note_held_before_hand_off(
    state: &AppState,
    session_id: &str,
    active_turn_generation: u64,
    federation: Option<&FederationExecutorHandoffIdentity>,
) {
    state.note_prompt_handoff_outcome(
        session_id,
        Some(active_turn_generation),
        PromptDeliveryOutcome::Rejected(
            "the dispatch was held before it reached the runtime; the prompt was not sent"
                .to_owned(),
        ),
        federation,
    );
    state.settle_in_flight_boot_workflow_retry(session_id, active_turn_generation, false);
}

fn deliver_prepared_turn_dispatch_now(
    state: &AppState,
    dispatch: TurnDispatch,
) -> TurnDispatchDeliveryOutcome {
    match handoff_prepared_turn_dispatch(state, dispatch) {
        Ok(HandoffPreparedTurnDispatchOutcome::Delivered) => TurnDispatchDeliveryOutcome::Delivered,
        Ok(HandoffPreparedTurnDispatchOutcome::Scheduled) => TurnDispatchDeliveryOutcome::Scheduled,
        Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend) => {
            TurnDispatchDeliveryOutcome::Held { error: None }
        }
        Ok(HandoffPreparedTurnDispatchOutcome::Superseded) => {
            TurnDispatchDeliveryOutcome::Superseded
        }
        Err(error) => TurnDispatchDeliveryOutcome::Rejected(error),
    }
}

#[derive(Debug)]
pub(crate) enum HandoffPreparedTurnDispatchOutcome {
    Delivered,
    Scheduled,
    Superseded,
    HeldBeforeSend,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_BEFORE_PROVIDER_SEND: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
    pub(crate) static TEST_CHANNEL_REFUSED: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

// Admission and its durable receipt are complete. The Stop fence and provider
// enqueue are arbitrated under the same lock; a pending Stop is not yet final.
pub(crate) fn handoff_prepared_turn_dispatch(
    state: &AppState,
    mut dispatch: TurnDispatch,
) -> Result<HandoffPreparedTurnDispatchOutcome, ApiError> {
    if state.host_is_shutting_down() {
        state.hold_unsent_dispatch_for_shutdown(&dispatch);
        return Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend);
    }
    let active_turn_generation = dispatch.active_turn_generation();
    let human_prompt_id = dispatch.human_prompt_id().map(str::to_owned);
    let runtime_token = dispatch.runtime_token().clone();
    let session_id = dispatch.session_id().to_owned();
    let mailbox_notification = dispatch.mailbox_notification().cloned();
    let federation_identity = dispatch.federation_handoff().cloned();

    loop {
        let preparation = match &dispatch {
            TurnDispatch::PersistentCodex {
                command,
                service_tier,
                sender,
                ..
            } => Some(state.prepare_codex_service_tier_off_lock(
                &session_id,
                &runtime_token,
                active_turn_generation,
                &command.model,
                service_tier,
                sender,
            )),
            _ => None,
        };
        if state.host_is_shutting_down() {
            state.hold_unsent_dispatch_for_shutdown(&dispatch);
            return Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend);
        }
        match preparation {
            None => break,
            Some(Ok(CodexServiceTierPreparation::Ready(tier))) => {
                let TurnDispatch::PersistentCodex {
                    command,
                    service_tier,
                    ..
                } = &mut dispatch
                else {
                    unreachable!("only Codex dispatches prepare a service tier")
                };
                command.service_tier = tier.clone();
                // A deferred replay must not repeat discovery or lose its resolved tier.
                *service_tier = Ok(tier);
                break;
            }
            Some(Ok(CodexServiceTierPreparation::PendingStop)) => {
                let mut inner = state.inner.lock().expect("state mutex poisoned");
                let Some(index) = inner.find_session_index(&session_id) else {
                    return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
                };
                let record = &mut inner.sessions[index];
                if !record.runtime.matches_runtime_token(&runtime_token)
                    || record.active_turn_generation != active_turn_generation
                {
                    return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
                }
                if record.runtime_stop_in_progress {
                    {
                        record
                            .deferred_stop_callbacks
                            .push(DeferredStopCallback::TurnHandoff {
                                active_turn_generation,
                                dispatch: DeferredTurnHandoff(Arc::new(Mutex::new(Some(dispatch)))),
                            });
                        return Ok(HandoffPreparedTurnDispatchOutcome::Scheduled);
                    }
                }
                if record.session.status != SessionStatus::Active {
                    return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
                }
                // Stop failed between discovery arbitration and callback
                // capture. Retry with the original unresolved Fast intent.
            }
            Some(Ok(CodexServiceTierPreparation::Superseded)) => {
                return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
            }
            Some(Err(error)) => {
                let detail = format!(
                    "failed to resolve Codex Fast before dispatch: {error:#}. Retry or select Standard with /fast or settings"
                );
                return if record_rejected_turn_dispatch_with_federation(
                    state,
                    &session_id,
                    &detail,
                    mailbox_notification.as_ref(),
                    &runtime_token,
                    active_turn_generation,
                    federation_identity.as_ref(),
                ) {
                    Err(ApiError::internal(detail))
                } else {
                    Ok(HandoffPreparedTurnDispatchOutcome::Superseded)
                };
            }
        }
    }

    state.prepare_ordinary_opening_root_before_handoff(
        &session_id,
        &runtime_token,
        active_turn_generation,
    );
    state.prepare_declared_run_before_handoff(&session_id, &runtime_token, active_turn_generation);
    let reject_federation = |error: ApiError| {
        if record_rejected_turn_dispatch_with_federation(
            state,
            &session_id,
            &error.message,
            mailbox_notification.as_ref(),
            &runtime_token,
            active_turn_generation,
            federation_identity.as_ref(),
        ) {
            Err(error)
        } else {
            Ok(HandoffPreparedTurnDispatchOutcome::Superseded)
        }
    };
    let federation_handoff = match state.prepare_federation_executor_handoff(
        &session_id,
        &runtime_token,
        active_turn_generation,
        federation_identity.as_ref(),
    ) {
        Ok(handoff) => handoff,
        Err(error) => return reject_federation(error),
    };
    let relay_handoff = match mailbox_notification
        .as_ref()
        .map(|notification| state.prepare_mailbox_relay_dispatch_authority(notification))
        .transpose()
    {
        Ok(authority) => authority.flatten(),
        Err(error) => return reject_federation(error),
    };
    let typed_request = match state
        .typed_launcher_handoff_request(mailbox_notification.as_ref(), relay_handoff.as_ref())
    {
        Ok(request) => request,
        Err(error) => return reject_federation(error),
    };
    let named_root_authority = dispatch.named_root_continuation().map(|(continuation, _)| {
        state.revalidate_named_root_continuation_for_handoff(&session_id, continuation)
    });
    let is_named_root_continuation = named_root_authority.is_some();
    let resumed_pause_epoch = dispatch.resumed_pause_epoch();
    let admission = match relay_handoff
        .as_ref()
        .map(|authority| authority.lock())
        .transpose()
    {
        Ok(admission) => admission,
        Err(error) => return reject_federation(mailbox_api_error(error)),
    };
    #[cfg(test)]
    if let Some(hook) = TEST_BEFORE_PROVIDER_SEND.take() {
        hook();
    }
    // Keep this exact relay admission ordered with disable/revoke and the
    // unbounded provider enqueue, not merely with an earlier off-lock read.
    let (mut inner, relay_link) = match admission {
        Some(admission) => (admission._inner, admission._link),
        None => (state.inner.lock().expect("state mutex poisoned"), None),
    };
    if matches!(&dispatch, TurnDispatch::PersistentCodex { .. })
        && let Err(error) = state.codex_account.check_dispatch()
    {
        drop(inner);
        drop(relay_link);
        return reject_federation(error);
    }
    if let Some((operation, _, _)) = &federation_handoff {
        if let Err(error) = federation_executor_target_locked(&inner, operation) {
            drop(inner);
            drop(relay_link);
            return reject_federation(error);
        }
    }
    let human_handoff = human_prompt_id.is_some()
        && inner.find_session_index(&session_id).is_some_and(|index| {
            let record = &inner.sessions[index];
            human_prompt_handoff_allowed(record, active_turn_generation)
                && record.human_prompt_turn.as_ref().is_some_and(|owner| {
                    Some(owner.prompt_id.as_str()) == human_prompt_id.as_deref()
                })
                && !session_resource_reset_in_progress(&inner, record)
        });
    if human_prompt_id.is_some() && !human_handoff {
        drop(inner);
        drop(relay_link);
        let detail = "human prompt ownership or reset fence changed before provider handoff";
        return match state.fail_rejected_turn_delivery(
            &session_id,
            &runtime_token,
            active_turn_generation,
            detail,
        ) {
            Ok(true) => Err(ApiError::conflict(detail)),
            Ok(false) => Ok(HandoffPreparedTurnDispatchOutcome::Superseded),
            Err(error) => Err(ApiError::internal(format!(
                "{detail}; failed to retain unsent turn: {error:#}"
            ))),
        };
    }
    let index = inner.find_session_index(&session_id);
    let resource_held = index.is_some_and(|index| {
        let record = &inner.sessions[index];
        record.engram.observation_delete_requested
            || session_resource_reset_in_progress(&inner, record)
    });
    if resource_held && !is_named_root_continuation {
        drop(inner);
        drop(relay_link);
        note_held_before_hand_off(
            state,
            &session_id,
            active_turn_generation,
            federation_identity.as_ref(),
        );
        return Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend);
    }
    let source_root_notice_delivery;
    {
        let Some(index) = index else {
            return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
        };
        let guarded_wait = crate::prompt_queue::workflow_waits::guards_handoff(
            &inner,
            index,
            active_turn_generation,
        );
        let record = &mut inner.sessions[index];
        if !record.runtime.matches_runtime_token(&runtime_token)
            || record.active_turn_generation != active_turn_generation
        {
            return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
        }
        if record.runtime_stop_in_progress || guarded_wait {
            let callback = DeferredStopCallback::TurnHandoff {
                active_turn_generation,
                dispatch: DeferredTurnHandoff(Arc::new(Mutex::new(Some(dispatch)))),
            };
            if record.runtime_stop_in_progress {
                record.deferred_stop_callbacks.push(callback);
            } else {
                crate::prompt_queue::workflow_waits::hold_handoff(
                    &mut inner,
                    &session_id,
                    callback,
                );
            }
            return Ok(HandoffPreparedTurnDispatchOutcome::Scheduled);
        }
        if record.session.status != SessionStatus::Active {
            return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
        }
        if record.native_handoff_invalidated(active_turn_generation) {
            let reason = "Queue authority changed before native wait handoff";
            let claim = state.claim_terminalization_locked(
                &mut inner,
                index,
                &runtime_token,
                active_turn_generation,
                None,
                Some(reason),
            );
            drop(inner);
            drop(relay_link);
            if let Some(claim) = claim {
                state
                    .finish_invalidated_wait(
                        &session_id,
                        &runtime_token,
                        active_turn_generation,
                        reason,
                        claim,
                    )
                    .map_err(|error| ApiError::internal(format!("{reason}: {error:#}")))?;
            }
            return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
        }
        let named_root_refusal = if resource_held {
            Some(ApiError::conflict(
                "Session removal or resource reset held the named-root continuation before delivery.",
            ))
        } else {
            dispatch
                .named_root_continuation()
                .zip(named_root_authority)
                .and_then(|((continuation, prepared_binding), authority)| {
                    authority
                        .and_then(|(connection, live_binding)| {
                            check_named_root_continuation_handoff_locked(
                                &inner,
                                &inner.sessions[index],
                                continuation,
                                prepared_binding,
                                &connection,
                                &live_binding,
                            )
                        })
                        .err()
                })
        };
        if let Some(error) = named_root_refusal {
            let retired = state.retire_unsent_named_root_promotion_locked(
                &mut inner,
                index,
                &error.message,
            )?;
            drop(inner);
            drop(relay_link);
            if let Some(prompt_id) = retired {
                if resource_held {
                    return Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend);
                }
                state.dispatch_released_queued_prompt(&session_id, &prompt_id);
                return Err(error);
            }
            return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
        }
        {
            source_root_notice_delivery =
                refresh_engram_source_root_notices_locked(&mut inner, index);
            let opening_unconfirmed = inner.sessions[index]
                .engram
                .unadmitted_active_turn
                .as_ref()
                .is_some_and(|trace| {
                    trace.generation == active_turn_generation && trace.opening_prepared
                })
                .then(|| engram_turn_root_capture_explained_locked(&inner, &session_id).err())
                .flatten();
            let record = &mut inner.sessions[index];
            if opening_unconfirmed.is_some() {
                mark_runtime_observation_source_uncertain(record);
            }
            refresh_engram_source_root_prompt_locked(
                record,
                &mut dispatch,
                &source_root_notice_delivery,
                opening_unconfirmed,
            );
        }
    }

    // Publication of shutdown and this unbounded channel enqueue are ordered
    // by the watch read guard; no fallible store work runs under it.
    let host_shutdown = state.shutdown_signal_tx.borrow();
    if *host_shutdown {
        drop(host_shutdown);
        drop(inner);
        drop(relay_link);
        state.hold_unsent_dispatch_for_shutdown(&dispatch);
        return Ok(HandoffPreparedTurnDispatchOutcome::HeldBeforeSend);
    }
    if let Some((operation, write_ahead, _)) = &federation_handoff {
        let index = index.expect("current remote session checked");
        let delivery = inner.sessions[index]
            .prompt_deliveries
            .get_mut(&operation.queue_identity())
            .filter(|delivery| {
                delivery.turn_generation == Some(active_turn_generation)
                    && delivery.federation_operation.as_ref() == Some(operation)
                    && delivery.write_ahead == *write_ahead
                    && delivery.disposition == PromptDeliveryDisposition::HandingOff
            });
        let Some(delivery) = delivery else {
            // A changed nonce belongs to its successor. Nothing from the old
            // carrier may reject or settle that newer attempt.
            return Ok(HandoffPreparedTurnDispatchOutcome::Superseded);
        };
        if delivery.federation_handoff_started {
            return Ok(HandoffPreparedTurnDispatchOutcome::Delivered);
        }
        delivery.federation_handoff_started = true;
    }
    // Channels are unbounded. ACP lifecycle lock order is state -> lifecycle;
    // lifecycle waiters must release that lock before accessing AppState.
    let (agent, sent) = match dispatch {
        TurnDispatch::PersistentClaude {
            command, sender, ..
        } => (
            "Claude",
            sender
                .send(ClaudeRuntimeCommand::Prompt(command))
                .map_err(|error| error.to_string()),
        ),
        TurnDispatch::PersistentCodex {
            command, sender, ..
        } => (
            "Codex",
            sender
                .send(CodexRuntimeCommand::Prompt {
                    session_id: session_id.clone(),
                    command,
                })
                .map_err(|error| error.to_string()),
        ),
        TurnDispatch::PersistentAcp {
            command,
            sender,
            turn_lifecycle,
            ..
        } => {
            set_acp_turn_active(&turn_lifecycle, true);
            let sent = sender
                .send(AcpRuntimeCommand::Prompt(command))
                .map_err(|error| error.to_string());
            if sent.is_err() {
                set_acp_turn_active(&turn_lifecycle, false);
            }
            ("ACP", sent)
        }
    };
    drop(host_shutdown);
    if let Some(index) = index {
        if is_named_root_continuation
            && sent.is_err()
            && inner.sessions[index].discard_unsent_named_root_observation()
        {
            inner.invalidate_workspace_watch_roots();
        }
        observe_provider_handoff(
            &mut inner.sessions[index],
            active_turn_generation,
            sent.is_ok(),
        );
        if is_named_root_continuation && sent.is_ok() {
            EngramHost::turn_running_beside(&mut inner, index);
            if resumed_pause_epoch == Some(inner.sessions[index].auto_dispatch_pause_epoch)
                && inner.sessions[index].orchestrator_auto_dispatch_blocked
            {
                inner
                    .session_mut_by_index(index)
                    .expect("current continuation")
                    .set_auto_dispatch_blocked(false);
                if let Err(error) = state.commit_session_locked(&mut inner, &session_id) {
                    eprintln!(
                        "named-root continuation> failed to persist the resumed pause for `{session_id}`: {error:#}"
                    );
                }
            }
        }
    }
    if sent.is_ok() {
        if let Some(index) = index {
            inner.sessions[index]
                .session_role_notice
                .acknowledge_delivery(active_turn_generation);
        }
        let turns = &mut inner.test_runs.typed_launch_turns;
        if let Some(previous) = turns.remove(&session_id) {
            previous.wake_waiters();
        }
        if agent == "Codex"
            && let Some(request) = typed_request
        {
            turns.insert(
                session_id.clone(),
                TypedTestLaunchTurn::new(runtime_token.clone(), active_turn_generation, request),
            );
        }
    }
    if let Err(error) = sent {
        let detail = format!("failed to queue prompt for {agent} session: {error}");
        // Once the channel has returned the native command, no intake may
        // observe its turn without the exact replacement at the FIFO head.
        let claim = index
            .filter(|&index| {
                mailbox_notification.is_none()
                    && federation_identity.is_none()
                    && inner.sessions[index].native_wait_before_send(active_turn_generation)
            })
            .and_then(|index| {
                state.claim_terminalization_locked(
                    &mut inner,
                    index,
                    &runtime_token,
                    active_turn_generation,
                    None,
                    Some(&detail),
                )
            });
        drop(inner);
        drop(relay_link);
        #[cfg(test)]
        if let Some(hook) = TEST_CHANNEL_REFUSED.take() {
            hook();
        }
        if let Some(claim) = claim {
            return match state.finish_rejected_turn_delivery(
                &session_id,
                &runtime_token,
                active_turn_generation,
                &detail,
                claim,
            ) {
                Ok(false) => Ok(HandoffPreparedTurnDispatchOutcome::Superseded),
                Ok(true) => Err(ApiError::internal(detail)),
                Err(error) => Err(ApiError::internal(format!(
                    "{detail}. Failed recording rejection: {error:#}"
                ))),
            };
        }
        let rejected = record_rejected_turn_dispatch_with_federation(
            state,
            &session_id,
            &detail,
            mailbox_notification.as_ref(),
            &runtime_token,
            active_turn_generation,
            federation_identity.as_ref(),
        );
        return if rejected {
            Err(ApiError::internal(detail))
        } else {
            Ok(HandoffPreparedTurnDispatchOutcome::Superseded)
        };
    }
    if !source_root_notice_delivery.is_empty() {
        let index = index.expect("current notice handoff owns session");
        let session_id = inner.sessions[index].session.id.clone();
        acknowledge_engram_root_retirements_locked(
            &mut inner,
            &session_id,
            &source_root_notice_delivery,
        );
        acknowledge_engram_source_root_notices_locked(
            &mut inner.sessions[index],
            &source_root_notice_delivery,
        );
    }
    if human_handoff {
        let index = index.expect("human handoff owns session");
        let record = &mut inner.sessions[index];
        let prompt_id = record
            .human_prompt_turn
            .as_ref()
            .expect("human handoff owner")
            .prompt_id
            .clone();
        // The qualified owner may be an explicit choice of a legacy envelope.
        // Its original source stays on the receipt; it is not relabelled Human.
        if let Some(position) = record
            .queued_prompts
            .iter()
            .position(|queued| queued.pending_prompt.id == prompt_id)
        {
            record.queued_prompts.remove(position);
            record.sync_removed_queue([prompt_id]);
            inner.stamp_session_at_index(index);
            if let Err(error) = state.commit_locked(&mut inner) {
                eprintln!("human prompt> failed persisting provider handoff: {error:#}");
            }
        }
    }
    drop(inner);
    drop(relay_link);
    state.acknowledge_engram_context_nudge_delivery(&session_id, active_turn_generation);
    state.acknowledge_engram_source_root_line_delivery(&session_id, active_turn_generation);
    if let Some(notification) = mailbox_notification.as_ref() {
        state.mark_mailbox_notification_delivered(notification);
    }
    Ok(HandoffPreparedTurnDispatchOutcome::Delivered)
}

#[derive(Debug)]
pub(crate) struct RemoteLifecycleActionGuard {
    pub(crate) remote_id: String,
    pub(crate) in_flight: Arc<Mutex<HashSet<String>>>,
}

impl Drop for RemoteLifecycleActionGuard {
    fn drop(&mut self) {
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        in_flight.remove(&self.remote_id);
    }
}

#[cfg(test)]
pub(crate) fn dispatch_turn_and_snapshot(
    state: &AppState,
    session_id: &str,
    request: SendMessageRequest,
) -> Result<SendMessageRouteResponse, ApiError> {
    dispatch_turn_and_snapshot_with_origin(state, session_id, request, None)
}

pub(crate) fn dispatch_turn_and_snapshot_with_origin(
    state: &AppState,
    session_id: &str,
    request: SendMessageRequest,
    origin: Option<ExplicitPromptOrigin>,
) -> Result<SendMessageRouteResponse, ApiError> {
    let is_peer_message = request.source_session_id.is_some();
    if origin.is_some() && !explicit_human_request(&request) {
        return Err(ApiError::bad_request(
            "a human prompt cannot carry an automated sender",
        ));
    }
    let mut accepted_prompt_id = None;
    let dispatch = match origin {
        Some(ExplicitPromptOrigin::Human) => state.dispatch_human_turn_with_acceptance(
            session_id,
            request,
            &mut accepted_prompt_id,
        )?,
        None => state.dispatch_turn(session_id, request)?,
    };
    let message_disposition = is_peer_message.then(|| match &dispatch {
        DispatchTurnResult::Dispatched(_) => PeerMessageDisposition::DeliveredToIdleSession,
        DispatchTurnResult::DispatchedAfterQueue(_) | DispatchTurnResult::Queued => {
            PeerMessageDisposition::QueuedBehindActiveTurn
        }
    });
    match dispatch {
        DispatchTurnResult::Dispatched(dispatch)
        | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
            deliver_turn_dispatch(state, dispatch).into_intake_result(
                state,
                session_id,
                accepted_prompt_id.as_deref(),
            )?;
        }
        DispatchTurnResult::Queued => {}
    }
    Ok(SendMessageRouteResponse {
        state: state.summary_snapshot(),
        message_disposition,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendMessageRouteResponse {
    #[serde(flatten)]
    pub(crate) state: StateResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    message_disposition: Option<PeerMessageDisposition>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum PeerMessageDisposition {
    DeliveredToIdleSession,
    QueuedBehindActiveTurn,
}

/// Returns the backend health response.
pub(crate) async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        server_instance_id: state.server_instance_id.clone(),
    })
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct StateQuery {
    #[serde(default, rename = "nativeOnly")]
    native_only: Option<String>,
}

/// Gets state.
///
/// Captures an immutable metadata cut under StateInner, then materializes and
/// serializes after release, all inside `spawn_blocking`. The async worker
/// hands the resulting bytes to hyper without doing that synchronous work.
/// Host-to-host peer sync passes `nativeOnly=1` to request only sessions and
/// orchestrators natively owned by this host.
pub(crate) async fn get_state(
    State(state): State<AppState>,
    query: Result<Query<StateQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let native_only = matches!(
        query,
        Ok(Query(StateQuery {
            native_only: Some(ref value),
        })) if value == "1"
    );
    let output_budget = output_budget_bytes();
    let (body, revision) = run_blocking_api(move || {
        let snapshot = if native_only {
            state.native_only_summary_snapshot()
        } else {
            state.summary_snapshot()
        };
        encode_json_bounded(&snapshot, output_budget)
            .map(|body| (body, snapshot.revision))
            .map_err(|err| {
                output_encoding_api_error_at(err, "state", Some(snapshot.revision), None)
            })
    })
    .await?;
    Ok((
        axum::Extension(OutputSizeRevision(revision)),
        [(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetSessionQuery {
    #[serde(default)]
    pub(crate) tail: Option<usize>,
    #[serde(default)]
    handoff_from: Option<String>,
    #[serde(default)]
    handoff_to: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GetSessionHistoryQuery {
    #[serde(default)]
    pub(crate) before: Option<String>,
    #[serde(default)]
    pub(crate) after: Option<String>,
    #[serde(default)]
    pub(crate) around: Option<usize>,
    #[serde(default)]
    pub(crate) start: Option<usize>,
    #[serde(default)]
    pub(crate) from: Option<String>,
    #[serde(default = "default_session_history_page_limit")]
    pub(crate) limit: usize,
}

fn default_session_history_page_limit() -> usize {
    SESSION_HISTORY_PAGE_MAX_MESSAGES
}

/// Gets one bounded recent suffix of a session.
pub(crate) async fn get_session(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<GetSessionQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) =
        query.map_err(|rejection| api_query_rejection("session query", rejection))?;
    let parse_handoff_bound = |value: &Option<String>| {
        value
            .as_deref()
            .map(|value| {
                chrono::DateTime::parse_from_rfc3339(value)
                    .map_err(|_| ApiError::bad_request("handoff bounds must be RFC3339 timestamps"))
            })
            .transpose()
    };
    let handoff_from = parse_handoff_bound(&query.handoff_from)?;
    let handoff_to = parse_handoff_bound(&query.handoff_to)?;
    if handoff_from
        .zip(handoff_to)
        .is_some_and(|(from, to)| from >= to)
    {
        return Err(ApiError::bad_request("handoffFrom must precede handoffTo"));
    }
    if matches!(query.tail, Some(0)) {
        return Err(ApiError::bad_request("session tail must be at least 1"));
    }
    if let Some(message_limit) = query.tail {
        if message_limit > SESSION_TAIL_HYDRATION_MAX_MESSAGES {
            return Err(ApiError::bad_request(format!(
                "session tail must be at most {SESSION_TAIL_HYDRATION_MAX_MESSAGES}"
            )));
        }
    }

    let output_budget = output_budget_bytes();
    let (body, revision) = run_blocking_api(move || {
        let mut response = state.get_session_tail(
            &session_id,
            query.tail.unwrap_or(SESSION_TAIL_DEFAULT_MESSAGES),
        )?;
        if handoff_from.is_some() || handoff_to.is_some() {
            response.session.provider_handoffs.retain(|row| {
                chrono::DateTime::parse_from_rfc3339(&row.at).is_ok_and(|at| {
                    handoff_from.is_none_or(|from| at >= from)
                        && handoff_to.is_none_or(|to| at < to)
                })
            });
        }
        encode_json_bounded(&response, output_budget)
            .map(|body| (body, response.revision))
            .map_err(|err| {
                output_encoding_api_error_at(
                    err,
                    "session_tail",
                    Some(response.revision),
                    Some(&session_id),
                )
            })
    })
    .await?;
    Ok((
        axum::Extension(OutputSizeRevision(revision)),
        [(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response())
}

/// Gets one bounded page of transcript history before an optional message id.
pub(crate) async fn get_session_history(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    query: Result<Query<GetSessionHistoryQuery>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) =
        query.map_err(|rejection| api_query_rejection("session history query", rejection))?;
    if query.limit == 0 {
        return Err(ApiError::bad_request(
            "session history limit must be at least 1",
        ));
    }
    if query.limit > SESSION_HISTORY_PAGE_MAX_MESSAGES {
        return Err(ApiError::bad_request(format!(
            "session history limit must be at most {SESSION_HISTORY_PAGE_MAX_MESSAGES}"
        )));
    }
    if query.before.as_deref().is_some_and(str::is_empty) {
        return Err(ApiError::bad_request(
            "session history before cursor must not be empty",
        ));
    }
    if query.after.as_deref().is_some_and(str::is_empty) {
        return Err(ApiError::bad_request(
            "session history after cursor must not be empty",
        ));
    }
    let selector_count = usize::from(query.before.is_some())
        + usize::from(query.after.is_some())
        + usize::from(query.around.is_some())
        + usize::from(query.start.is_some())
        + usize::from(query.from.is_some());
    if selector_count > 1 {
        return Err(ApiError::bad_request(
            "session history accepts only one of before, after, around, start, or from",
        ));
    }
    if query.from.as_deref().is_some_and(|from| from != "start") {
        return Err(ApiError::bad_request(
            "session history from must be `start` when provided",
        ));
    }
    let output_budget = output_budget_bytes();
    let (body, revision) = run_blocking_api(move || {
        let response = state.get_session_history(
            &session_id,
            query.before.as_deref(),
            query.after.as_deref(),
            query.around,
            query.start,
            query.from.as_deref() == Some("start"),
            query.limit,
        )?;
        encode_json_bounded(&response, output_budget)
            .map(|body| (body, response.revision))
            .map_err(|err| {
                output_encoding_api_error_at(
                    err,
                    "session_history",
                    Some(response.revision),
                    Some(&session_id),
                )
            })
    })
    .await?;
    Ok((
        axum::Extension(OutputSizeRevision(revision)),
        [(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response())
}

/// Lists workspace layouts.
pub(crate) async fn list_workspace_layouts(
    State(state): State<AppState>,
) -> Result<Json<WorkspaceLayoutsResponse>, ApiError> {
    let response = run_blocking_api(move || state.list_workspace_layouts()).await?;
    Ok(Json(response))
}

/// Gets workspace layout.
pub(crate) async fn get_workspace_layout(
    State(state): State<AppState>,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<WorkspaceLayoutResponse>, ApiError> {
    let response = run_blocking_api(move || state.get_workspace_layout(&workspace_id)).await?;
    Ok(Json(response))
}

/// Stores a workspace layout.
///
/// Intentionally returns the saved document, while DELETE on the same route
/// returns the remaining summaries. Save callers may need the full persisted
/// document; delete callers only need the switcher list.
pub(crate) async fn put_workspace_layout(
    State(state): State<AppState>,
    AxumPath(workspace_id): AxumPath<String>,
    Json(request): Json<PutWorkspaceLayoutRequest>,
) -> Result<Json<WorkspaceLayoutResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.put_workspace_layout(&workspace_id, request)).await?;
    Ok(Json(response))
}

pub(crate) async fn patch_workspace_label(
    State(state): State<AppState>,
    AxumPath(workspace_id): AxumPath<String>,
    Json(request): Json<PatchWorkspaceLabelRequest>,
) -> Result<Json<WorkspaceLayoutResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.patch_workspace_label(&workspace_id, request)).await?;
    Ok(Json(response))
}

/// Deletes a workspace layout.
///
/// Intentionally returns the remaining workspace summaries, while PUT on the
/// same route returns the single saved document. See put_workspace_layout for
/// the rationale behind the asymmetric response shapes.
pub(crate) async fn delete_workspace_layout(
    State(state): State<AppState>,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<WorkspaceLayoutsResponse>, ApiError> {
    let response = run_blocking_api(move || state.delete_workspace_layout(&workspace_id)).await?;
    Ok(Json(response))
}

impl AppState {
    /// Returns the project digest payload rendered for the Telegram
    /// bot and mobile-dashboard surfaces. Thin wrapper around
    /// [`Self::build_project_digest_summary`] that converts into
    /// the wire response shape.
    pub(crate) fn project_digest(
        &self,
        project_id: &str,
    ) -> Result<ProjectDigestResponse, ApiError> {
        Ok(self
            .build_project_digest_summary(project_id)?
            .into_response())
    }

    /// Runs a digest action (approve / reject / fix-it / continue / stop)
    /// for a project. Validates the action is still in the current
    /// `proposed_actions` set before dispatching — rejects with 409
    /// if the project state has advanced and the requested action is
    /// no longer valid.
    pub(crate) fn execute_project_action(
        &self,
        project_id: &str,
        action_id: &str,
    ) -> Result<ProjectDigestResponse, ApiError> {
        let action = ProjectActionId::parse(action_id)?;
        let summary = self.build_project_digest_summary(project_id)?;
        if !summary.proposed_actions.contains(&action) {
            return Err(ApiError::conflict(format!(
                "action `{}` is not currently available for project `{}`",
                action.as_str(),
                summary.headline
            )));
        }

        match action {
            ProjectActionId::Approve => {
                let target = summary
                    .pending_approval_target
                    .ok_or_else(|| ApiError::conflict("project does not have a live approval"))?;
                let _ = self.update_approval(
                    &target.session_id,
                    &target.message_id,
                    ApprovalDecision::Accepted,
                )?;
            }
            ProjectActionId::Reject => {
                let target = summary
                    .pending_approval_target
                    .ok_or_else(|| ApiError::conflict("project does not have a live approval"))?;
                let _ = self.update_approval(
                    &target.session_id,
                    &target.message_id,
                    ApprovalDecision::Rejected,
                )?;
            }
            ProjectActionId::Continue
            | ProjectActionId::FixIt
            | ProjectActionId::KeepIterating
            | ProjectActionId::AskAgentToCommit => {
                let session_id = summary.primary_session_id.clone().ok_or_else(|| {
                    ApiError::conflict("project does not have a session to target")
                })?;
                let prompt = action
                    .prompt()
                    .ok_or_else(|| ApiError::internal("project action prompt is missing"))?;
                let mut accepted_prompt_id = None;
                let dispatch = self.dispatch_human_turn_with_acceptance(
                    &session_id,
                    SendMessageRequest {
                        text: prompt.to_owned(),
                        expanded_text: None,
                        attachments: Vec::new(),
                        source_session_id: None,
                        source_mailbox: None,
                    },
                    &mut accepted_prompt_id,
                )?;
                match dispatch {
                    DispatchTurnResult::Dispatched(dispatch)
                    | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                        deliver_turn_dispatch(self, dispatch).into_intake_result(
                            self,
                            &session_id,
                            accepted_prompt_id.as_deref(),
                        )?;
                    }
                    DispatchTurnResult::Queued => {}
                }
            }
            ProjectActionId::Stop => {
                let session_id = summary
                    .primary_session_id
                    .clone()
                    .ok_or_else(|| ApiError::conflict("project does not have a session to stop"))?;
                let _ = self.request_stop_session(&session_id)?;
            }
            ProjectActionId::ReviewInTermal => {}
        }

        self.project_digest(project_id)
    }

    fn remote_config_for_action(&self, remote_id: &str) -> Result<RemoteConfig, ApiError> {
        validate_remote_id_value(remote_id)?;
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_remote(remote_id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("remote `{remote_id}` not found")))
    }

    pub(crate) fn begin_remote_lifecycle_action(
        &self,
        remote_id: &str,
        remote_name: &str,
    ) -> Result<RemoteLifecycleActionGuard, ApiError> {
        let mut in_flight = self
            .remote_lifecycle_actions_in_flight
            .lock()
            .expect("remote lifecycle action mutex poisoned");
        if !in_flight.insert(remote_id.to_owned()) {
            return Err(ApiError::conflict(format!(
                "remote `{remote_name}` already has a lifecycle action running"
            )));
        }
        Ok(RemoteLifecycleActionGuard {
            remote_id: remote_id.to_owned(),
            in_flight: self.remote_lifecycle_actions_in_flight.clone(),
        })
    }

    pub(crate) fn register_remote_termal(
        &self,
        remote_id: &str,
        request: RemoteRegisterRequest,
    ) -> Result<RemoteActionResponse, ApiError> {
        let remote = self.remote_config_for_action(remote_id)?;
        let script = remote_register_script(&request.source_path)?;
        let _guard = self.begin_remote_lifecycle_action(&remote.id, &remote.name)?;
        run_remote_ssh_script(&remote, "registration", &script)
    }

    pub(crate) fn upgrade_remote_termal(
        &self,
        remote_id: &str,
    ) -> Result<RemoteActionResponse, ApiError> {
        let remote = self.remote_config_for_action(remote_id)?;
        let _guard = self.begin_remote_lifecycle_action(&remote.id, &remote.name)?;
        upgrade_remote_ssh(&remote)
    }

    /// Builds project digest summary.
    fn build_project_digest_summary(
        &self,
        project_id: &str,
    ) -> Result<ProjectDigestSummary, ApiError> {
        let inputs = self.project_digest_inputs(project_id)?;
        let git_status = self.load_project_git_status_best_effort(&inputs.project);
        let pending_approval = find_latest_project_pending_approval(&inputs.sessions);
        let pending_interaction = if pending_approval.is_none() {
            find_latest_project_pending_nonapproval_interaction(&inputs.sessions)
        } else {
            None
        };
        let error_session = if pending_approval.is_none() && pending_interaction.is_none() {
            inputs
                .sessions
                .iter()
                .rev()
                .find(|record| record.status == SessionStatus::Error)
        } else {
            None
        };
        let active_session = if pending_approval.is_none()
            && pending_interaction.is_none()
            && error_session.is_none()
        {
            inputs
                .sessions
                .iter()
                .rev()
                .find(|record| record.status == SessionStatus::Active)
        } else {
            None
        };
        let prompt_target_session = latest_project_prompt_target_session(&inputs.sessions);
        let summary_session = pending_approval
            .as_ref()
            .map(|(record, _)| *record)
            .or_else(|| pending_interaction.as_ref().map(|(record, _)| *record))
            .or(error_session)
            .or(active_session)
            .or_else(|| {
                inputs
                    .sessions
                    .iter()
                    .rev()
                    .find(|record| record.has_messages)
            })
            .or_else(|| inputs.sessions.last());
        // A finished delegation child keeps no resident transcript: take its
        // progress from its last stored window, read off the state lock.
        let cold_summary_session = summary_session
            .filter(|record| record.latest_progress_summary.is_none() && record.has_messages)
            .and_then(|record| {
                let window = self.read_cold_session_window(&record.id).ok().flatten()?;
                Some(ProjectDigestSession {
                    latest_progress_summary: latest_project_progress_summary(&window.messages),
                    ..record.clone()
                })
            });
        let summary_session = cold_summary_session.as_ref().or(summary_session);
        let summary_session_id = summary_session.map(|record| record.id.clone());
        let prompt_target_session_id = prompt_target_session.map(|record| record.id.clone());
        let summary_deep_link = Some(build_project_deep_link(
            &inputs.project.id,
            summary_session_id.as_deref(),
        ));
        let worktree_dirty = git_status.as_ref().is_some_and(|status| !status.is_clean);

        if let Some((record, message_id)) = pending_approval {
            let (done_summary, mut source_message_ids) =
                select_project_done_summary(summary_session, git_status.as_ref(), false);
            if !source_message_ids.contains(&message_id) {
                source_message_ids.insert(0, message_id.clone());
            }
            return Ok(ProjectDigestSummary {
                headline: inputs.project.name,
                project_id: inputs.project.id,
                primary_session_id: summary_session_id,
                done_summary: normalize_project_text(
                    &done_summary,
                    "Work paused while waiting for approval.",
                ),
                current_status: "Waiting on your decision.".to_owned(),
                proposed_actions: vec![
                    ProjectActionId::Approve,
                    ProjectActionId::Reject,
                    ProjectActionId::ReviewInTermal,
                ],
                deep_link: summary_deep_link,
                pending_approval_target: Some(ProjectApprovalTarget {
                    session_id: record.id.clone(),
                    message_id,
                }),
                source_message_ids,
            });
        }

        if let Some((record, message_id)) = pending_interaction {
            let (done_summary, mut source_message_ids) =
                select_project_done_summary(summary_session, git_status.as_ref(), false);
            if !source_message_ids.contains(&message_id) {
                source_message_ids.insert(0, message_id);
            }
            let mut proposed_actions = vec![ProjectActionId::ReviewInTermal];
            if summary_session_id.is_some() {
                proposed_actions.push(ProjectActionId::Stop);
            }
            return Ok(ProjectDigestSummary {
                headline: inputs.project.name,
                project_id: inputs.project.id,
                primary_session_id: summary_session_id,
                done_summary: normalize_project_text(
                    &done_summary,
                    "Work is waiting on a response in TermAl.",
                ),
                current_status: normalize_project_text(
                    &record.preview,
                    "Waiting on input in TermAl.",
                ),
                proposed_actions,
                deep_link: summary_deep_link,
                pending_approval_target: None,
                source_message_ids,
            });
        }

        if let Some(record) = error_session {
            let (done_summary, source_message_ids) =
                select_project_done_summary(summary_session, git_status.as_ref(), false);
            let mut proposed_actions = vec![ProjectActionId::ReviewInTermal];
            let action_target_session_id = prompt_target_session_id.clone();
            let action_target_deep_link = Some(build_project_deep_link(
                &inputs.project.id,
                action_target_session_id.as_deref(),
            ));
            if action_target_session_id.is_some() {
                proposed_actions.insert(0, ProjectActionId::FixIt);
            }
            return Ok(ProjectDigestSummary {
                headline: inputs.project.name,
                project_id: inputs.project.id,
                primary_session_id: action_target_session_id,
                done_summary: normalize_project_text(
                    &done_summary,
                    "The last turn ended in an error.",
                ),
                current_status: normalize_project_text(&record.preview, "Needs attention."),
                proposed_actions,
                deep_link: action_target_deep_link,
                pending_approval_target: None,
                source_message_ids,
            });
        }

        if let Some(record) = active_session {
            let (done_summary, source_message_ids) =
                select_project_done_summary(summary_session, git_status.as_ref(), false);
            return Ok(ProjectDigestSummary {
                headline: inputs.project.name,
                project_id: inputs.project.id,
                primary_session_id: summary_session_id,
                done_summary: normalize_project_text(&done_summary, "The agent is still working."),
                current_status: active_project_status_text(record),
                proposed_actions: vec![ProjectActionId::Stop, ProjectActionId::ReviewInTermal],
                deep_link: summary_deep_link,
                pending_approval_target: None,
                source_message_ids,
            });
        }

        if worktree_dirty {
            let (done_summary, source_message_ids) =
                select_project_done_summary(summary_session, git_status.as_ref(), true);
            let mut proposed_actions = vec![ProjectActionId::ReviewInTermal];
            if prompt_target_session_id.is_some() {
                proposed_actions.push(ProjectActionId::AskAgentToCommit);
                proposed_actions.push(ProjectActionId::KeepIterating);
            }
            let action_target_session_id = prompt_target_session_id.clone();
            let action_target_deep_link = Some(build_project_deep_link(
                &inputs.project.id,
                action_target_session_id.as_deref(),
            ));
            return Ok(ProjectDigestSummary {
                headline: inputs.project.name,
                project_id: inputs.project.id,
                primary_session_id: action_target_session_id,
                done_summary: normalize_project_text(
                    &done_summary,
                    "The working tree has changes ready for review.",
                ),
                current_status: "Changes are ready for review.".to_owned(),
                proposed_actions,
                deep_link: action_target_deep_link,
                pending_approval_target: None,
                source_message_ids,
            });
        }

        let (done_summary, source_message_ids) =
            select_project_done_summary(summary_session, git_status.as_ref(), false);
        let action_target_session_id = prompt_target_session_id;
        let action_target_deep_link = Some(build_project_deep_link(
            &inputs.project.id,
            action_target_session_id.as_deref(),
        ));
        let proposed_actions = if action_target_session_id.is_some() {
            vec![ProjectActionId::Continue, ProjectActionId::ReviewInTermal]
        } else {
            vec![ProjectActionId::ReviewInTermal]
        };
        Ok(ProjectDigestSummary {
            headline: inputs.project.name,
            project_id: inputs.project.id,
            primary_session_id: action_target_session_id,
            done_summary: normalize_project_text(&done_summary, "No agent work has started yet."),
            current_status: "Idle and unblocked.".to_owned(),
            proposed_actions,
            deep_link: action_target_deep_link,
            pending_approval_target: None,
            source_message_ids,
        })
    }

    /// Collects the `ProjectDigestInputs` bundle (project metadata
    /// + visible sessions + orchestrator instances) under a single
    /// state-mutex acquisition so the caller can compute the digest
    /// without re-locking per field.
    pub(crate) fn project_digest_inputs(
        &self,
        project_id: &str,
    ) -> Result<ProjectDigestInputs, ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let project = inner
            .find_project(project_id)
            .cloned()
            .ok_or_else(|| ApiError::not_found("project not found"))?;
        let sessions = inner
            .sessions
            .iter()
            .filter(|record| {
                !record.hidden && record.session.project_id.as_deref() == Some(project_id)
            })
            .map(project_digest_session_from_record)
            .collect();
        Ok(ProjectDigestInputs { project, sessions })
    }

    /// Loads project Git status best effort.
    fn load_project_git_status_best_effort(&self, project: &Project) -> Option<GitStatusResponse> {
        if project.remote_id == LOCAL_REMOTE_ID {
            let workdir = normalize_git_workdir_path(FsPath::new(&project.root_path)).ok()?;
            let repo_root = resolve_git_repo_root(&workdir).ok()?;
            return load_git_status_for_repo_root(&workdir, repo_root.as_deref(), false).ok();
        }
        let scope = self
            .remote_scope_for_request(None, Some(project.id.as_str()))
            .ok()
            .flatten()?;
        self.remote_get_json(
            &scope,
            "/api/git/status",
            vec![("path".to_owned(), project.root_path.clone())],
        )
        .ok()
    }
}

pub(crate) fn latest_project_prompt_target_session(
    sessions: &[ProjectDigestSession],
) -> Option<&ProjectDigestSession> {
    // Keep this aligned with `find_latest_telegram_project_prompt_session`;
    // both choose the automatic Telegram prompt target when the digest primary
    // points at a delegated child or another non-promptable session.
    sessions.iter().rev().find(|record| {
        record.parent_delegation_id.is_none() && record.status != SessionStatus::Error
    })
}

/// Runs blocking API.
pub(crate) async fn run_blocking_api<T, F>(operation: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|err| ApiError::internal(format!("blocking task failed: {err}")))?
}

pub(crate) fn api_json_rejection(label: &str, rejection: JsonRejection) -> ApiError {
    let status = match &rejection {
        JsonRejection::JsonDataError(_) | JsonRejection::JsonSyntaxError(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        _ => rejection.status(),
    };
    ApiError::from_status(
        status,
        format!("invalid {label} JSON: {}", rejection.body_text()),
    )
}

pub(crate) fn api_query_rejection(label: &str, rejection: QueryRejection) -> ApiError {
    ApiError::from_status(
        rejection.status(),
        format!("invalid {label}: {}", rejection.body_text()),
    )
}

/// Creates session.
pub(crate) async fn create_session(
    State(state): State<AppState>,
    Json(request): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<CreateSessionResponse>), ApiError> {
    let response = run_blocking_api(move || state.create_session(request)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Creates a local child delegation, including an isolated writable Worker.
pub(crate) async fn create_session_delegation(
    AxumPath(parent_session_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<CreateDelegationRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<DelegationResponse>), ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("delegation request", rejection))?;
    let response =
        run_blocking_api(move || state.create_read_only_delegation(&parent_session_id, request))
            .await?;
    Ok((delegation_turn_response_status(&response), Json(response)))
}

/// 201 for a delegation whose turn was started; 202 when it was created but
/// its turn is held, so a client that reads only the status still knows the
/// work was accepted and has not run.
pub(crate) fn delegation_turn_response_status(response: &DelegationResponse) -> StatusCode {
    if response
        .first_turn
        .as_ref()
        .is_some_and(|turn| turn.state == DelegationTurnDeliveryState::Held)
    {
        StatusCode::ACCEPTED
    } else {
        StatusCode::CREATED
    }
}

/// Lists compact delegation metadata owned by one parent session.
pub(crate) async fn list_session_delegations(
    AxumPath(parent_session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<DelegationListResponse>, ApiError> {
    let response = run_blocking_api(move || state.list_delegations(&parent_session_id)).await?;
    Ok(Json(response))
}

/// Gets delegation status and metadata.
pub(crate) async fn get_delegation_status(
    AxumPath((parent_session_id, delegation_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<DelegationStatusResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.get_delegation(&parent_session_id, &delegation_id)).await?;
    Ok(Json(response))
}

/// Gets a completed delegation result packet.
pub(crate) async fn get_delegation_result(
    AxumPath((parent_session_id, delegation_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    query: Result<Query<DelegationResultSelection>, QueryRejection>,
) -> Result<Json<DelegationResultResponse>, ApiError> {
    let Query(selection) =
        query.map_err(|rejection| api_query_rejection("delegation result query", rejection))?;
    let response = run_blocking_api(move || {
        state.get_delegation_result_selected(&parent_session_id, &delegation_id, &selection)
    })
    .await?;
    Ok(Json(response))
}

/// Gets one bounded UTF-8-safe page of child output or the summary fallback.
pub(crate) async fn get_delegation_result_output(
    AxumPath((parent_session_id, delegation_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    query: Result<Query<DelegationResultOutputQuery>, QueryRejection>,
) -> Result<Json<DelegationResultOutputResponse>, ApiError> {
    let Query(query) = query
        .map_err(|rejection| api_query_rejection("delegation result output query", rejection))?;
    let response = run_blocking_api(move || {
        state.get_delegation_result_output_selected(
            &parent_session_id,
            &delegation_id,
            query.offset_bytes,
            query.limit_bytes,
            &DelegationResultSelection {
                submission_attempt: query.submission_attempt,
                result_id: query.result_id,
            },
        )
    })
    .await?;
    Ok(Json(response))
}

/// Cancels a running delegation child session.
pub(crate) async fn cancel_delegation(
    AxumPath((parent_session_id, delegation_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<DelegationStatusResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.cancel_delegation(&parent_session_id, &delegation_id))
            .await?;
    Ok(Json(response))
}

/// Delivers a follow-up prompt to a completed delegation, resuming its child session.
pub(crate) async fn followup_delegation(
    AxumPath((parent_session_id, delegation_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<FollowupDelegationRequest>,
) -> Result<(StatusCode, Json<DelegationStatusResponse>), ApiError> {
    let response = run_blocking_api(move || {
        state.followup_delegation(&parent_session_id, &delegation_id, request.message)
    })
    .await?;
    Ok((
        delegation_status_turn_response_status(&response),
        Json(response),
    ))
}

/// 200 for a follow-up or resume whose turn was started; 202 when its turn is
/// held, as for a spawn (`delegation_turn_response_status`).
fn delegation_status_turn_response_status(response: &DelegationStatusResponse) -> StatusCode {
    if response
        .turn
        .as_ref()
        .is_some_and(|turn| turn.state == DelegationTurnDeliveryState::Held)
    {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    }
}

/// Resumes a delegation's held turn when its hold offers that.
pub(crate) async fn resume_delegation(
    AxumPath((parent_session_id, delegation_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<DelegationStatusResponse>), ApiError> {
    let response =
        run_blocking_api(move || state.resume_delegation(&parent_session_id, &delegation_id))
            .await?;
    Ok((
        delegation_status_turn_response_status(&response),
        Json(response),
    ))
}

/// Schedules a parent resume after one or more delegations become terminal.
pub(crate) async fn create_delegation_wait(
    AxumPath(parent_session_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<CreateDelegationWaitRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<DelegationWaitResponse>), ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("delegation wait request", rejection))?;
    let response =
        run_blocking_api(move || state.create_delegation_wait(&parent_session_id, request)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Lists conversation markers for one session.
pub(crate) async fn list_session_markers(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<ConversationMarkersResponse>, ApiError> {
    let response = run_blocking_api(move || state.list_conversation_markers(&session_id)).await?;
    Ok(Json(response))
}

/// Creates a conversation marker.
pub(crate) async fn create_session_marker(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<CreateConversationMarkerRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<ConversationMarkerResponse>), ApiError> {
    let Json(request) = request
        .map_err(|rejection| api_json_rejection("conversation marker request", rejection))?;
    let response =
        run_blocking_api(move || state.create_conversation_marker(&session_id, request)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Updates a conversation marker.
pub(crate) async fn update_session_marker(
    AxumPath((session_id, marker_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    request: Result<Json<UpdateConversationMarkerRequest>, JsonRejection>,
) -> Result<Json<ConversationMarkerResponse>, ApiError> {
    let Json(request) = request
        .map_err(|rejection| api_json_rejection("conversation marker request", rejection))?;
    let response = run_blocking_api(move || {
        state.update_conversation_marker(&session_id, &marker_id, request)
    })
    .await?;
    Ok(Json(response))
}

/// Deletes a conversation marker.
pub(crate) async fn delete_session_marker(
    AxumPath((session_id, marker_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<DeleteConversationMarkerResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.delete_conversation_marker(&session_id, &marker_id)).await?;
    Ok(Json(response))
}

/// Creates project.
pub(crate) async fn create_project(
    State(state): State<AppState>,
    Json(request): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<CreateProjectResponse>), ApiError> {
    let response = run_blocking_api(move || state.create_project(request)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Deletes project.
pub(crate) async fn delete_project(
    AxumPath(project_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.delete_project(&project_id)).await?;
    Ok(Json(response))
}

/// Patches a project's Engram host-adapter settings after validating the
/// external installation without holding TermAl's global state mutex.
pub(crate) async fn update_project_engram_settings(
    AxumPath(project_id): AxumPath<String>,
    State(state): State<AppState>,
    axum::Extension(limiter): axum::Extension<EngramReadinessLimiter>,
    request: Result<Json<UpdateProjectEngramSettingsRequest>, JsonRejection>,
) -> Result<Json<StateResponse>, ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("Engram project settings", rejection))?;
    // Connection changes arbitrate their real resource reset in the transaction.
    let permit = if request.enabled {
        Some(acquire_engram_readiness(limiter)?)
    } else {
        None
    };
    let response = run_blocking_api(move || {
        let _permit = permit;
        state.patch_project_engram_settings(&project_id, request)
    })
    .await?;
    Ok(Json(response))
}

/// Verifies proposed Engram settings without changing the project. The
/// response is redacted and the subsequent PATCH repeats all validation.
pub(crate) async fn verify_project_engram_settings(
    AxumPath(project_id): AxumPath<String>,
    State(state): State<AppState>,
    axum::Extension(limiter): axum::Extension<EngramReadinessLimiter>,
    request: Result<Json<UpdateProjectEngramSettingsRequest>, JsonRejection>,
) -> Result<Json<VerifyProjectEngramSettingsResponse>, ApiError> {
    let Json(request) = request
        .map_err(|rejection| api_json_rejection("Engram settings verification", rejection))?;
    let permit = acquire_engram_readiness(limiter)?;
    let response = run_blocking_api(move || {
        let _permit = permit;
        state.verify_project_engram_settings(&project_id, request)
    })
    .await?;
    Ok(Json(response))
}

/// Updates the machine-scoped Engram executable and home. Repository
/// declarations and per-project tier selection are separate contracts.
pub(crate) async fn update_engram_host_settings(
    State(state): State<AppState>,
    request: Result<Json<UpdateEngramHostSettingsRequest>, JsonRejection>,
) -> Result<Json<StateResponse>, ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("Engram host settings", rejection))?;
    let response = run_blocking_api(move || state.update_engram_host_settings(request)).await?;
    Ok(Json(response))
}

/// Gets project digest.
pub(crate) async fn get_project_digest(
    AxumPath(project_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<ProjectDigestResponse>, ApiError> {
    if !PROJECT_DIGESTS_ENABLED {
        return Err(ApiError::not_found(
            "project digests are temporarily disabled",
        ));
    }
    let response = run_blocking_api(move || state.project_digest(&project_id)).await?;
    Ok(Json(response))
}

/// Dispatches project action.
pub(crate) async fn dispatch_project_action(
    AxumPath((project_id, action_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<ProjectDigestResponse>, ApiError> {
    if !PROJECT_DIGESTS_ENABLED {
        return Err(ApiError::not_found(
            "project digest actions are temporarily disabled",
        ));
    }
    let response =
        run_blocking_api(move || state.execute_project_action(&project_id, &action_id)).await?;
    Ok(Json(response))
}

/// Updates app settings.
pub(crate) async fn update_app_settings(
    State(state): State<AppState>,
    Json(request): Json<UpdateAppSettingsRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.update_app_settings(request)).await?;
    Ok(Json(response))
}

pub(crate) async fn register_remote_termal(
    AxumPath(remote_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<RemoteRegisterRequest>, JsonRejection>,
) -> Result<Json<RemoteActionResponse>, ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("remote register request", rejection))?;
    let response =
        run_blocking_api(move || state.register_remote_termal(&remote_id, request)).await?;
    Ok(Json(response))
}

pub(crate) async fn upgrade_remote_termal(
    AxumPath(remote_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<RemoteActionResponse>, ApiError> {
    let response = run_blocking_api(move || state.upgrade_remote_termal(&remote_id)).await?;
    Ok(Json(response))
}

/// Picks project root.
pub(crate) async fn pick_project_root(
    State(state): State<AppState>,
) -> Result<Json<PickProjectRootResponse>, ApiError> {
    let default_workdir = state.default_workdir.clone();
    let path = tokio::task::spawn_blocking(move || pick_project_root_path(&default_workdir))
        .await
        .map_err(|err| ApiError::internal(format!("folder picker task failed: {err}")))??;
    Ok(Json(PickProjectRootResponse { path }))
}

/// Updates session settings.
pub(crate) async fn update_session_settings(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(request): Json<UpdateSessionSettingsRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.update_session_settings(&session_id, request)).await?;
    Ok(Json(response))
}

/// Refreshes session model options.
pub(crate) async fn refresh_session_model_options(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.refresh_session_model_options(&session_id)).await?;
    Ok(Json(response))
}

/// Lists the MCP servers visible to the owning Codex app-server.
pub(crate) async fn list_codex_mcp_servers(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<CodexMcpServersResponse>, ApiError> {
    let response = run_blocking_api(move || state.list_codex_mcp_servers(&session_id)).await?;
    Ok(Json(response))
}

/// Forks Codex thread.
pub(crate) async fn fork_codex_thread(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<(StatusCode, Json<CreateSessionResponse>), ApiError> {
    let response = run_blocking_api(move || state.fork_codex_thread(&session_id)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

/// Archives Codex thread.
pub(crate) async fn archive_codex_thread(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.archive_codex_thread(&session_id)).await?;
    Ok(Json(response))
}

/// Unarchives Codex thread.
pub(crate) async fn unarchive_codex_thread(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.unarchive_codex_thread(&session_id)).await?;
    Ok(Json(response))
}

/// Compacts Codex thread.
pub(crate) async fn compact_codex_thread(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.compact_codex_thread(&session_id)).await?;
    Ok(Json(response))
}

/// Rolls back Codex thread.
pub(crate) async fn rollback_codex_thread(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(request): Json<CodexThreadRollbackRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.rollback_codex_thread(&session_id, request.num_turns))
            .await?;
    Ok(Json(response))
}

pub(crate) async fn send_message(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(route_request): Json<SendMessageRouteRequest>,
) -> Result<Response, ApiError> {
    let snapshot = run_blocking_api({
        let state = state.clone();
        let session_id = session_id.clone();
        move || {
            let SendMessageRouteRequest {
                prompt: request,
                origin,
            } = route_request;
            if origin.is_some() && !explicit_human_request(&request) {
                return Err(ApiError::bad_request(
                    "a human prompt cannot carry an automated sender",
                ));
            }
            // Explicit UI input may reopen a finished child. Runtime queues and
            // peer deliveries still pass through the terminal dispatch fence.
            let followup = if request.source_session_id.is_none()
                && request.source_mailbox.is_none()
            {
                let inner = state.inner.lock().expect("state mutex poisoned");
                inner
                    .delegations
                    .iter()
                    .find(|delegation| {
                        delegation.child_session_id == session_id
                            && delegation.agent == Agent::Codex
                            && matches!(
                                delegation.status,
                                DelegationStatus::Completed | DelegationStatus::Failed
                            )
                    })
                    .map(|delegation| (delegation.parent_session_id.clone(), delegation.id.clone()))
            } else {
                None
            };
            if let Some((parent, delegation)) = followup {
                if origin == Some(ExplicitPromptOrigin::Human) {
                    state.followup_human_delegation_request(&parent, &delegation, request)?;
                } else {
                    state.followup_delegation_request(&parent, &delegation, request)?;
                }
                Ok(SendMessageRouteResponse {
                    state: state.summary_snapshot(),
                    message_disposition: None,
                })
            } else {
                dispatch_turn_and_snapshot_with_origin(&state, &session_id, request, origin)
            }
        }
    })
    .await?;

    Ok((
        StatusCode::ACCEPTED,
        json_output_response(
            &snapshot,
            output_budget_bytes(),
            ResponseMutationOutcome::Accepted,
        ),
    )
        .into_response())
}

/// Cancels queued prompt.
pub(crate) async fn cancel_queued_prompt(
    AxumPath((session_id, prompt_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.cancel_queued_prompt(&session_id, &prompt_id)).await?;
    Ok(Json(response))
}

/// Resumes a queue paused by Stop.
pub(crate) async fn resume_session_queue(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<Json<StateResponse>, ApiError> {
    // Existing clients send an empty JSON-typed POST. Optional<Json<_>>
    // still attempts to parse that empty body and rejects it before Resume.
    let request = if body.is_empty() {
        None
    } else {
        Some(
            serde_json::from_slice::<ResumeQueueRequest>(&body)
                .map_err(|_| ApiError::bad_request("invalid queue resume request"))?,
        )
    };
    let response = run_blocking_api(move || match request {
        Some(ResumeQueueRequest {
            origin: Some(ExplicitPromptOrigin::Human),
            human_choice: Some(selection),
        }) => state.resume_selected_human_prompt(&session_id, selection),
        Some(ResumeQueueRequest {
            human_choice: Some(_),
            ..
        }) => Err(ApiError::bad_request(
            "an exact human queue choice requires explicit human origin",
        )),
        _ => state.resume_session_queue(&session_id),
    })
    .await?;
    Ok(Json(response))
}

/// Stops session.
pub(crate) async fn stop_session(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.request_stop_session(&session_id)).await?;
    Ok(Json(response))
}

/// Kills session.
pub(crate) async fn kill_session(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || state.kill_session(&session_id)).await?;
    Ok(Json(response))
}

/// Submits approval.
pub(crate) async fn submit_approval(
    AxumPath((session_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<ApprovalRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response =
        run_blocking_api(move || state.update_approval(&session_id, &message_id, request.decision))
            .await?;
    Ok(Json(response))
}

/// Submits user input.
pub(crate) async fn submit_user_input(
    AxumPath((session_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<UserInputSubmissionRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || {
        state.submit_user_input(&session_id, &message_id, request.answers, request.declined)
    })
    .await?;
    Ok(Json(response))
}

/// Submits MCP elicitation.
pub(crate) async fn submit_mcp_elicitation(
    AxumPath((session_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<McpElicitationSubmissionRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || {
        state.submit_codex_mcp_elicitation(
            &session_id,
            &message_id,
            request.action,
            request.content,
        )
    })
    .await?;
    Ok(Json(response))
}

/// Submits Codex app request.
pub(crate) async fn submit_codex_app_request(
    AxumPath((session_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<CodexAppRequestSubmissionRequest>,
) -> Result<Json<StateResponse>, ApiError> {
    let response = run_blocking_api(move || {
        state.submit_codex_app_request(&session_id, &message_id, request.result)
    })
    .await?;
    Ok(Json(response))
}
