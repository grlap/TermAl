// Read-side of `AppState`: snapshot builders, the agent-readiness
// cache, remote SSE-fallback dedup, the workspace file watcher spawn,
// and a handful of session-state readers (`claude_approval_mode`,
// `cursor_mode`, `session_matches_runtime_token`, `clear_runtime`).
//
// Everything here either returns a value to a caller without
// mutating state, or performs targeted session-record cleanup
// (`clear_runtime`). Mutation-heavy routes live in their dedicated
// files — session CRUD in `session/crud.rs`, turn dispatch in
// `turn_dispatch.rs`, settings sync in `session/sync.rs`, and the
// commit/broadcast pipeline in `sse_broadcast.rs`.
//
// Snapshot semantics. `snapshot()` and `snapshot_from_inner()` both
// build metadata-first production-shaped state snapshots. `snapshot()`
// refreshes the agent-readiness cache via filesystem I/O *before*
// locking `inner`, then reads the freshly-populated cache under the
// lock, so the returned `StateResponse` reflects current CLI
// availability. It captures the existing immutable metadata cut under
// that lock, then materializes the response after release. Callers of
// `snapshot_from_inner()` already hold the lock; that builder reuses
// `cached_agent_readiness()` without filesystem I/O. This is the
// cache-staleness tradeoff documented in `sse_broadcast.rs`.
//
// Tests that need to inspect internal transcript state must call the
// explicit `full_snapshot()` helper instead of relying on a cfg(test)
// behavior split in `snapshot()`.
//
// Remote SSE fallback dedup. When a remote-proxy SSE stream drops,
// this host falls back to polling the remote's `/state` endpoint.
// The three `_remote_sse_fallback_*` methods track which remotes
// already received a resync so the fallback loop doesn't re-push
// identical snapshots back to clients.

use crate::agent_readiness::collect_agent_readiness;
#[cfg(test)]
use crate::delegation_mcp::delegation_child_requires_structured_review_result;
use crate::delegations::delegation_state_summary_from_record;
#[cfg(test)]
use crate::delegations::delegation_summary_from_record;
use crate::engram::host_adapter::sha256_hex;
#[cfg(test)]
use crate::gemini::GeminiReasoning;
use crate::messages::session_message_count;
use crate::prompt_queue::QueuePauseReason;
use crate::remote::{RemoteConnection, RemoteRequestLease, RemoteSessionTarget};
use crate::session::{
    RuntimeToken, SessionHistorySelector, normalize_body_sequence_pair,
    projected_pending_prompt_identities, projected_pending_prompts,
};
use crate::state::broadcast::filter_state_response_native_only;
use crate::state::{AppState, SessionRecord, StateInner, collect_workspace_layout_summaries};
#[cfg(test)]
use crate::state::{TestApiPhaseObservation, TestApiPhaseTimer};
use crate::test_run::{SessionTestRunActivitySnapshot, TestRunOverviewSnapshot};
#[cfg(test)]
use crate::test_support::temp_root::TestTempRoot;
use crate::turns::{RemoteConfig, default_claude_approval_mode};
#[cfg(test)]
use crate::turns::{
    default_codex_approval_policy, default_codex_reasoning_effort, default_codex_sandbox_mode,
    default_cursor_mode, stamp_now,
};
#[cfg(test)]
use crate::wire::PendingPrompt;
#[cfg(test)]
use crate::wire::{
    Agent, CommandStatus, CreateSessionRequest, CursorMode, DelegationAttemptState, DelegationMode,
    DelegationRecord, DelegationStatus, DelegationWritePolicy, DeltaEvent, FullStateSnapshot,
};
use crate::wire::{
    AgentReadiness, ApiError, ApiErrorKind, ClaudeApprovalMode, Session, SessionHistoryResponse,
    SessionLiveActivity, SessionResponse, SessionStatus, StateResponse, StateSessionSummary,
    mirrored_delegation_child_ids,
};
#[cfg(not(test))]
use crate::workspace_watch::run_workspace_file_watcher;
use anyhow::{Result, anyhow};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

// Without a limit of its own a request falls back to the HTTP client's
// default, a budget a busy host can exceed while a loopback fixture answers.
// In tests the hydration limit is the shared deadlock guard instead.
#[cfg(test)]
const REMOTE_VISIBLE_SESSION_HYDRATION_TIMEOUT: Option<Duration> =
    Some(crate::session::TEST_PHASE_DEADLOCK_GUARD);
#[cfg(not(test))]
const REMOTE_VISIBLE_SESSION_HYDRATION_TIMEOUT: Option<Duration> = Some(Duration::from_secs(5));
pub(crate) const SESSION_TAIL_DEFAULT_MESSAGES: usize = 20;
pub(crate) const SESSION_TAIL_HYDRATION_MAX_MESSAGES: usize = 64;

#[cfg(test)]
thread_local! {
    /// Runs once between a tail read's classification and its projection.
    pub(crate) static TEST_SESSION_TAIL_BETWEEN_LOCKS: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}
pub(crate) const SESSION_HISTORY_PAGE_MAX_MESSAGES: usize = 64;
const SESSION_LIVE_ACTIVITY_SUMMARY_MAX_CHARS: usize = 160;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_BEFORE_QUEUE_PROJECTION_HASH: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_BEFORE_SESSION_SUMMARY_PROJECT: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_BEFORE_STATE_SNAPSHOT_PROJECT: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn observe_state_snapshot_projection_for_test() {
    TEST_BEFORE_STATE_SNAPSHOT_PROJECT.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
}

fn bounded_live_activity_summary_text(value: &str) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= SESSION_LIVE_ACTIVITY_SUMMARY_MAX_CHARS {
        return normalized;
    }
    let mut bounded = normalized
        .chars()
        .take(SESSION_LIVE_ACTIVITY_SUMMARY_MAX_CHARS.saturating_sub(1))
        .collect::<String>();
    bounded.push('…');
    bounded
}

pub(crate) fn bounded_live_activity_summary(
    activity: &Option<SessionLiveActivity>,
) -> Option<SessionLiveActivity> {
    activity.as_ref().map(|activity| SessionLiveActivity {
        prompt: bounded_live_activity_summary_text(&activity.prompt),
        command: activity
            .command
            .as_deref()
            .map(bounded_live_activity_summary_text),
        command_status: activity.command_status,
    })
}

/// A remote tail repair may fall back to applying the narrow SSE delta when
/// transport or freshness prevents the bounded fetch itself.
pub(crate) fn is_recoverable_remote_tail_miss(err: &ApiError) -> bool {
    matches!(err.kind, Some(ApiErrorKind::RemoteConnectionUnavailable))
}

#[cfg(test)]
mod visible_session_hydration_error_tests {
    use super::*;

    struct TempStateDir;

    impl TempStateDir {
        fn new(prefix: &str) -> TestTempRoot {
            TestTempRoot::create(prefix)
        }
    }

    struct PersistWorkerShutdown<'a>(&'a AppState);

    impl Drop for PersistWorkerShutdown<'_> {
        fn drop(&mut self) {
            self.0.shutdown_persist_blocking();
        }
    }

    #[test]
    fn wire_sessions_expose_remote_owner_metadata() {
        let root = TempStateDir::new("termal-remote-owner-wire");
        let state_path = root.path().join("state.json");
        let templates_path = root.path().join("orchestrators.json");
        let state = AppState::new_with_paths(
            root.path().to_string_lossy().into_owned(),
            state_path,
            templates_path,
        )
        .expect("test state should initialize");
        let _persist_shutdown = PersistWorkerShutdown(&state);

        let local_session_id = state
            .create_session(CreateSessionRequest {
                gemini_inherited_effort: None,
                gemini_requested_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: Some("Local Session".to_owned()),
                agent: Some(Agent::Codex),
                workdir: Some(root.path().to_string_lossy().into_owned()),
                project_id: None,
                model: None,
                approval_policy: None,
                reasoning_effort: None,
                sandbox_mode: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
            })
            .expect("local session should be created")
            .session_id;
        let remote_session = StateSessionSummary {
            test_run_activity: SessionTestRunActivitySnapshot::default(),
            mailbox_participant_id: None,
            body_seq: None,
            body_seq_epoch: None,
            id: "remote-session-1".to_owned(),
            name: "Remote Proxy".to_owned(),
            role: None,
            emoji: Agent::Codex.avatar().to_owned(),
            agent: Agent::Codex,
            workdir: root.path().to_string_lossy().into_owned(),
            project_id: None,
            remote_id: None,
            model: Agent::Codex.default_model().to_owned(),
            model_options: Vec::new(),
            approval_policy: Some(default_codex_approval_policy()),
            reasoning_effort: Some(default_codex_reasoning_effort()),
            codex_fast_mode: false,
            sandbox_mode: Some(default_codex_sandbox_mode()),
            cursor_mode: None,
            claude_effort: None,
            claude_approval_mode: None,
            gemini_approval_mode: None,
            opencode_model: None,
            opencode_effort: None,
            opencode_current_effort: None,
            opencode_effort_options: Vec::new(),
            kimi_effort: None,
            kimi_current_effort: None,
            kimi_effort_options: Vec::new(),
            gemini_reasoning: GeminiReasoning::default(),
            opencode_mode: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            kimi_current_mode: None,
            opencode_current_mode: None,
            opencode_mode_options: Vec::new(),
            external_session_id: None,
            agent_commands_revision: 0,
            codex_thread_state: None,
            live_activity: None,
            status: SessionStatus::Idle,
            preview: "Remote session ready.".to_owned(),
            message_count: 0,
            markers: Vec::new(),
            queue_paused: false,
            provider_capacity_waiting: false,
            source_tracking_recovery: false,
            queue_projection_hash: Some("remote-queue-projection".to_owned()),
            session_mutation_stamp: Some(7),
            parent_delegation_id: None,
            mirrored_delegation_child: false,
        };
        state
            .apply_remote_delta_event(
                "ssh-lab",
                DeltaEvent::SessionCreated {
                    revision: 1,
                    session_id: remote_session.id.clone(),
                    session: remote_session,
                },
            )
            .expect("remote session-created delta should localize");
        let remote_session_id = {
            let inner = state.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_remote_session_index("ssh-lab", "remote-session-1")
                .expect("localized remote session should exist");
            inner.sessions[index].session.id.clone()
        };

        let summary = state.summary_snapshot();
        let remote_summary_session = summary
            .sessions
            .iter()
            .find(|session| session.id == remote_session_id)
            .expect("remote summary session should exist");
        assert_eq!(remote_summary_session.remote_id.as_deref(), Some("ssh-lab"));
        assert_eq!(
            remote_summary_session.queue_projection_hash.as_deref(),
            Some("remote-queue-projection")
        );
        let local_summary_session = summary
            .sessions
            .iter()
            .find(|session| session.id == local_session_id)
            .expect("local summary session should exist");
        assert!(local_summary_session.remote_id.is_none());

        let remote_detail = state
            .get_session(&remote_session_id)
            .expect("remote session detail should be available");
        assert_eq!(remote_detail.session.remote_id.as_deref(), Some("ssh-lab"));
        assert_eq!(
            remote_detail.session.queue_projection_hash.as_deref(),
            Some("remote-queue-projection")
        );
        let local_detail = state
            .get_session(&local_session_id)
            .expect("local session detail should be available");
        assert!(local_detail.session.remote_id.is_none());

        // A peer's local proxy copy of another host's session must never be
        // mirrored back as a new proxy session.
        let mut non_native_remote_session = remote_summary_session.clone();
        non_native_remote_session.id = "reflected-remote-session-2".to_owned();
        non_native_remote_session.remote_id = Some("untrusted-upstream-remote".to_owned());
        state
            .apply_remote_delta_event(
                "ssh-lab",
                DeltaEvent::SessionCreated {
                    revision: 2,
                    session_id: non_native_remote_session.id.clone(),
                    session: non_native_remote_session,
                },
            )
            .expect("non-native remote session-created delta should be ignored cleanly");
        let inner = state.inner.lock().expect("state mutex poisoned");
        assert!(
            inner
                .find_remote_session_index("ssh-lab", "reflected-remote-session-2")
                .is_none(),
            "non-native peer session must not create a local proxy"
        );
    }

    #[test]
    fn summary_snapshot_omits_pending_prompt_content() {
        let root = TempStateDir::new("termal-summary-pending-prompts");
        let state_path = root.path().join("state.json");
        let templates_path = root.path().join("orchestrators.json");
        let state = AppState::new_with_paths(
            root.path().to_string_lossy().into_owned(),
            state_path,
            templates_path,
        )
        .expect("test state should initialize");
        let _persist_shutdown = PersistWorkerShutdown(&state);
        let session_id = state
            .create_session(CreateSessionRequest {
                gemini_inherited_effort: None,
                gemini_requested_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: Some("Queued Session".to_owned()),
                agent: Some(Agent::Codex),
                workdir: Some(root.path().to_string_lossy().into_owned()),
                project_id: None,
                model: None,
                approval_policy: None,
                reasoning_effort: None,
                sandbox_mode: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
            })
            .expect("session should be created")
            .session_id;
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(&session_id)
                .expect("session should exist");
            inner.sessions[index]
                .session
                .pending_prompts
                .push(PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: "pending-1".to_owned(),
                    timestamp: "10:00".to_owned(),
                    text: "Sensitive queued prompt".to_owned(),
                    expanded_text: Some("Expanded sensitive queued prompt".to_owned()),
                    source: None,
                });
            inner.sessions[index].session.prompt_history =
                vec!["Sensitive historical prompt".to_owned()];
        }

        let summary = state.summary_snapshot();
        let summary_session = summary
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .expect("summary session should be present");
        let summary_json = serde_json::to_value(summary_session).expect("summary should serialize");
        assert!(summary_json.get("messages").is_none());
        assert!(summary_json.get("messagesLoaded").is_none());
        assert!(summary_json.get("pendingPrompts").is_none());
        assert!(summary_json.get("promptHistory").is_none());
        assert!(summary_json.get("promptHistoryRedacted").is_none());
        assert!(summary_json["queueProjectionHash"].is_string());
        assert!(!summary_json.to_string().contains("Sensitive queued prompt"));

        let targeted_session = state
            .get_session(&session_id)
            .expect("targeted session should be present")
            .session;
        assert_eq!(targeted_session.pending_prompts.len(), 1);
        assert_eq!(
            targeted_session.prompt_history,
            ["Sensitive historical prompt"]
        );
        assert!(!targeted_session.prompt_history_redacted);
        assert_eq!(
            targeted_session.pending_prompts[0].text,
            "Sensitive queued prompt"
        );
        assert_eq!(
            targeted_session.pending_prompts[0].expanded_text.as_deref(),
            Some("Expanded sensitive queued prompt")
        );
        assert_eq!(
            targeted_session.queue_projection_hash,
            summary_session.queue_projection_hash
        );
    }

    #[test]
    fn broad_state_snapshot_carries_delegation_links_and_mcp_capability() {
        let root = TempStateDir::new("termal-summary-delegation-links");
        let state = AppState::new_with_paths(
            root.path().to_string_lossy().into_owned(),
            root.path().join("state.sqlite"),
            root.path().join("orchestrators.json"),
        )
        .expect("test state should initialize");
        let _persist_shutdown = PersistWorkerShutdown(&state);
        let record = DelegationRecord {
            original_project_id: None,
            project_basis_recorded: false,
            id: "delegation-1".to_owned(),
            parent_session_id: "parent-session".to_owned(),
            child_session_id: "child-session".to_owned(),
            mode: DelegationMode::Reviewer,
            status: DelegationStatus::Completed,
            title: "Completed review".to_owned(),
            prompt: "/review-code".to_owned(),
            cwd: root.path().to_string_lossy().into_owned(),
            agent: Agent::Codex,
            model: None,
            write_policy: DelegationWritePolicy::ReadOnly,
            created_at: stamp_now(),
            started_at: Some(stamp_now()),
            completed_at: Some(stamp_now()),
            result: None,
            submitted_review_result: None,
            post_submission_transport_error: None,
            base_revision: None,
            review_result_recovery_probe_attempt: None,
            review_result_recovery_error: None,
            review_result_schema_version: None,
            queued_followup_prompt_id: None,
            review_result_submission_attempt: 1,
            acceptance_evaluation: None,
            attempt: DelegationAttemptState::default(),
        };
        let mut explorer_record = record.clone();
        explorer_record.id = "delegation-2".to_owned();
        explorer_record.child_session_id = "explorer-child-session".to_owned();
        explorer_record.mode = DelegationMode::Explorer;
        explorer_record.status = DelegationStatus::Running;
        explorer_record.title = "Active exploration".to_owned();
        explorer_record.prompt = "Inspect the implementation".to_owned();
        explorer_record.completed_at = None;
        explorer_record.review_result_submission_attempt = 0;
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            inner.delegations.push(record.clone());
            inner.delegations.push(explorer_record.clone());
        }

        let snapshot = state.summary_snapshot();
        let json = serde_json::to_value(&snapshot).expect("summary snapshot should serialize");
        let delegations = json["delegations"]
            .as_array()
            .expect("delegation links should be an array");
        let delegation = delegations
            .iter()
            .find(|delegation| delegation["id"] == record.id)
            .expect("reviewer delegation link should exist")
            .as_object()
            .expect("delegation link should be an object");
        assert_eq!(delegation.len(), 4);
        assert_eq!(delegation["id"], record.id);
        assert_eq!(delegation["childSessionId"], record.child_session_id);
        assert_eq!(delegation["mode"], "reviewer");
        assert_eq!(delegation["reviewResultRequired"], true);
        assert!(!delegation.contains_key("status"));
        assert!(!delegation.contains_key("title"));
        assert!(!delegation.contains_key("result"));
        assert!(delegation_child_requires_structured_review_result(
            &json,
            &record.child_session_id,
        ));
        let explorer_delegation = delegations
            .iter()
            .find(|delegation| delegation["id"] == explorer_record.id)
            .expect("explorer delegation link should exist")
            .as_object()
            .expect("explorer delegation link should be an object");
        assert_eq!(explorer_delegation.len(), 4);
        assert_eq!(explorer_delegation["mode"], "explorer");
        assert_eq!(explorer_delegation["reviewResultRequired"], false);
        assert!(!delegation_child_requires_structured_review_result(
            &json,
            &explorer_record.child_session_id,
        ));

        let mut legacy_state = json.clone();
        for link in legacy_state["delegations"].as_array_mut().unwrap() {
            link["reviewFreezeAllowed"] = serde_json::Value::Bool(true);
        }
        let restored: StateResponse = serde_json::from_value(legacy_state)
            .expect("older snapshots with the retired capability still load");
        let restored_review = restored
            .delegations
            .iter()
            .find(|link| link.id == record.id)
            .unwrap();
        assert_eq!(restored_review.child_session_id, record.child_session_id);
        assert_eq!(restored_review.mode, DelegationMode::Reviewer);
        assert!(restored_review.review_result_required);

        let mut incomplete_remote_json = json.clone();
        let incomplete_remote_delegation = incomplete_remote_json["delegations"]
            .as_array_mut()
            .expect("delegation links should be mutable")
            .iter_mut()
            .find(|delegation| delegation["id"] == record.id)
            .and_then(serde_json::Value::as_object_mut)
            .expect("reviewer delegation link should be mutable");
        incomplete_remote_delegation.remove("mode");
        incomplete_remote_delegation.remove("reviewResultRequired");
        assert!(!delegation_child_requires_structured_review_result(
            &incomplete_remote_json,
            &record.child_session_id,
        ));
        let error = match serde_json::from_value::<StateResponse>(incomplete_remote_json) {
            Ok(_) => panic!("current delegation summaries must carry capability metadata"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("missing field `mode`"));

        let scoped = serde_json::to_value(delegation_summary_from_record(&record))
            .expect("scoped delegation summary should serialize");
        assert_eq!(scoped["status"], "completed");
        assert_eq!(scoped["title"], "Completed review");
    }

    #[test]
    fn summary_snapshot_bounds_live_activity_but_targeted_detail_is_complete() {
        let root = TempStateDir::new("termal-summary-live-activity");
        let state = AppState::new_with_paths(
            root.path().to_string_lossy().into_owned(),
            root.path().join("state.sqlite"),
            root.path().join("orchestrators.json"),
        )
        .expect("test state should initialize");
        let _persist_shutdown = PersistWorkerShutdown(&state);
        let session_id = state
            .create_session(CreateSessionRequest {
                gemini_inherited_effort: None,
                gemini_requested_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: Some("Active Session".to_owned()),
                agent: Some(Agent::Codex),
                workdir: Some(root.path().to_string_lossy().into_owned()),
                project_id: None,
                model: None,
                approval_policy: None,
                reasoning_effort: None,
                sandbox_mode: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
            })
            .expect("session should be created")
            .session_id;
        let full_prompt = format!("{} PROMPT-TAIL", "private prompt ".repeat(40));
        let full_command = format!("{} COMMAND-TAIL", "private command ".repeat(40));
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(&session_id)
                .expect("session should exist");
            inner.sessions[index].session.status = SessionStatus::Active;
            inner.sessions[index].session.live_activity = Some(SessionLiveActivity {
                prompt: full_prompt.clone(),
                command: Some(full_command.clone()),
                command_status: Some(CommandStatus::Running),
            });
        }

        let summary = state.summary_snapshot();
        let summary_activity = summary
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.live_activity.as_ref())
            .expect("active summary should retain a bounded activity hint");
        assert!(summary_activity.prompt.chars().count() <= SESSION_LIVE_ACTIVITY_SUMMARY_MAX_CHARS);
        assert!(!summary_activity.prompt.contains("PROMPT-TAIL"));
        assert!(
            summary_activity
                .command
                .as_deref()
                .expect("summary command should remain available")
                .chars()
                .count()
                <= SESSION_LIVE_ACTIVITY_SUMMARY_MAX_CHARS
        );
        assert!(
            !summary_activity
                .command
                .as_deref()
                .expect("summary command should remain available")
                .contains("COMMAND-TAIL")
        );

        let targeted = state
            .get_session(&session_id)
            .expect("targeted session should load");
        let targeted_activity = targeted
            .session
            .live_activity
            .expect("targeted detail should retain activity");
        assert_eq!(targeted_activity.prompt, full_prompt);
        assert_eq!(
            targeted_activity.command.as_deref(),
            Some(full_command.as_str())
        );
    }
}

impl AppState {
    pub(crate) fn queue_projection_hash(record: &SessionRecord) -> String {
        #[cfg(test)]
        TEST_BEFORE_QUEUE_PROJECTION_HASH.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
        let identity_and_disposition =
            projected_pending_prompt_identities(record).collect::<Vec<_>>();
        let serialized = serde_json::to_vec(&(
            record.orchestrator_auto_dispatch_blocked,
            identity_and_disposition,
        ))
        .expect("queue projection identity should serialize");
        sha256_hex(&serialized)
    }

    pub(crate) fn wire_session_from_record(
        local_instance_id: &str,
        record: &SessionRecord,
    ) -> Session {
        let mut session = record.session.clone();
        if record.is_local_session() {
            session.provider_handoffs = record
                .provider_handoff_observations
                .rows
                .iter()
                .cloned()
                .collect();
            session.provider_handoff_history = Some(record.provider_handoff_observations.history());
        } else {
            session.provider_handoffs.clear();
            session.provider_handoff_history = None;
        }
        // The record owns remote-proxy identity; the wire field is a derived
        // UI/API projection and embedded session snapshots are not authoritative.
        session.remote_id = record.remote_id.clone();
        // The explicit-resume latch is record authority; every wire build
        // derives the projection from it so no code path can publish a
        // stale `queuePaused`, whichever site last flipped the latch.
        session.queue_paused = record.orchestrator_auto_dispatch_blocked;
        session.source_tracking_recovery = if record.is_local_session() {
            record.engram.observation_delete_requested
        } else {
            record.session.source_tracking_recovery
        };
        session.queue_projection_hash = if record.is_local_session() {
            Some(Self::queue_projection_hash(record))
        } else {
            record.session.queue_projection_hash.clone()
        };
        if record.is_local_session() && !record.queued_prompts.is_empty() {
            // QueuedPromptRecord owns the original queued content. Derive the
            // public queue from that record so an internal
            // preparation can never leak an older embedded Session projection.
            // Legacy/test-local records with no queue authority retain their
            // embedded projection until their next ordinary queue mutation.
            session.pending_prompts = projected_pending_prompts(record);
        }
        session.prompt_history_redacted = false;
        session.messages_loaded = record.session.messages_loaded;
        session.message_count = session_message_count(record);
        session.body_seq = record.wire_body_seq();
        session.body_seq_epoch = record.wire_body_seq_epoch(local_instance_id);
        session.session_mutation_stamp = Some(record.mutation_stamp);
        if session.status != SessionStatus::Active {
            session.live_activity = None;
        }
        session
    }

    fn session_tail_start_index(record: &SessionRecord, message_limit: usize) -> usize {
        let retained_message_count = message_limit.min(SESSION_TAIL_HYDRATION_MAX_MESSAGES);
        record
            .session
            .messages
            .len()
            .saturating_sub(retained_message_count)
    }

    pub(crate) fn wire_session_tail_from_record(
        local_instance_id: &str,
        record: &SessionRecord,
        message_limit: usize,
        messages_loaded: bool,
    ) -> Session {
        // Targeted session detail is authorized to carry the session's live
        // interaction state, including queued prompt bodies. Start from the
        // complete projection so new targeted fields cannot be silently lost,
        // then bound only the transcript payload.
        let mut session = Self::wire_session_from_record(local_instance_id, record);
        let source_messages = &record.session.messages;
        let start_index = Self::session_tail_start_index(record, message_limit);
        debug_assert!(
            !messages_loaded || start_index == 0,
            "tail projection cannot mark a strict suffix as fully loaded"
        );
        session.messages = source_messages.window(start_index..);
        session.messages_loaded = messages_loaded;
        session
    }

    /// Projection-cache inputs: stamped record metadata and local instance
    /// domain. Every field is also checked by the borrowed hit validator;
    /// new projection inputs must update it. Writers still use stamping
    /// accessors so persistence observes their changes.
    pub(crate) fn wire_session_summary_from_record(
        local_instance_id: &str,
        record: &SessionRecord,
    ) -> StateSessionSummary {
        #[cfg(test)]
        TEST_BEFORE_SESSION_SUMMARY_PROJECT.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook();
            }
        });
        let session = &record.session;
        let mut summary = StateSessionSummary {
            test_run_activity: SessionTestRunActivitySnapshot::default(),
            mailbox_participant_id: record.projected_mailbox_participant_id(),
            id: session.id.clone(),
            name: session.name.clone(),
            role: session.role.clone(),
            emoji: session.emoji.clone(),
            agent: session.agent,
            workdir: session.workdir.clone(),
            project_id: session.project_id.clone(),
            // Keep this in sync with `wire_session_from_record`: record metadata
            // is the source of truth for remote-proxy ownership.
            remote_id: record.remote_id.clone(),
            model: session.model.clone(),
            model_options: session.model_options.clone(),
            approval_policy: session.approval_policy,
            reasoning_effort: session.reasoning_effort,
            codex_fast_mode: session.codex_fast_mode,
            sandbox_mode: session.sandbox_mode,
            cursor_mode: session.cursor_mode,
            claude_effort: session.claude_effort,
            claude_approval_mode: session.claude_approval_mode,
            gemini_approval_mode: session.gemini_approval_mode,
            opencode_model: session.opencode_model.clone(),
            opencode_effort: session.opencode_effort.clone(),
            opencode_current_effort: session.opencode_current_effort.clone(),
            opencode_effort_options: session.opencode_effort_options.clone(),
            kimi_effort: session.kimi_effort.clone(),
            kimi_current_effort: session.kimi_current_effort.clone(),
            kimi_effort_options: session.kimi_effort_options.clone(),
            gemini_reasoning: session.gemini_reasoning.clone(),
            kimi_approval_mode: session.kimi_approval_mode,
            kimi_mode: session.kimi_mode,
            kimi_current_mode: session.kimi_current_mode.clone(),
            opencode_mode: session.opencode_mode.clone(),
            opencode_approval_mode: session.opencode_approval_mode,
            opencode_current_mode: session.opencode_current_mode.clone(),
            opencode_mode_options: session.opencode_mode_options.clone(),
            external_session_id: session.external_session_id.clone(),
            agent_commands_revision: session.agent_commands_revision,
            codex_thread_state: session.codex_thread_state,
            // Global metadata snapshots need only the short working hint used
            // by the session pane. Keep full user prompts and command bodies
            // on targeted session-detail responses.
            live_activity: (session.status == SessionStatus::Active)
                .then(|| bounded_live_activity_summary(&session.live_activity))
                .flatten(),
            status: session.status,
            preview: session.preview.clone(),
            message_count: session_message_count(record),
            markers: session.markers.clone(),
            // The paused-queue latch is metadata, not prompt content: the
            // pane needs it from the global snapshot to render the paused
            // card even before targeted detail hydrates the prompt bodies.
            // Derived from record authority, like the full projection.
            queue_paused: record.orchestrator_auto_dispatch_blocked,
            provider_capacity_waiting: session.provider_capacity_waiting,
            source_tracking_recovery: if record.is_local_session() {
                record.engram.observation_delete_requested
            } else {
                session.source_tracking_recovery
            },
            queue_projection_hash: if record.is_local_session() {
                Some(Self::queue_projection_hash(record))
            } else {
                session.queue_projection_hash.clone()
            },
            body_seq_epoch: if record.is_local_session() {
                Some(local_instance_id.to_owned())
            } else {
                record.session.body_seq_epoch.clone()
            },
            body_seq: if record.is_local_session() {
                record.wire_body_seq()
            } else {
                record.session.body_seq
            },
            session_mutation_stamp: Some(record.mutation_stamp),
            parent_delegation_id: session.parent_delegation_id.clone(),
            mirrored_delegation_child: session.mirrored_delegation_child,
        };
        normalize_body_sequence_pair(&mut summary.body_seq, &mut summary.body_seq_epoch);
        Self::debug_assert_session_summary_matches_full_projection(
            local_instance_id,
            record,
            &summary,
        );
        summary
    }

    #[cfg(debug_assertions)]
    fn debug_assert_session_summary_matches_full_projection(
        local_instance_id: &str,
        record: &SessionRecord,
        summary: &StateSessionSummary,
    ) {
        let full = Self::wire_session_from_record(local_instance_id, record);
        debug_assert_eq!(summary.id, full.id);
        debug_assert_eq!(summary.name, full.name);
        debug_assert_eq!(summary.role, full.role);
        debug_assert_eq!(summary.emoji, full.emoji);
        debug_assert_eq!(summary.agent, full.agent);
        debug_assert_eq!(summary.workdir, full.workdir);
        debug_assert_eq!(summary.project_id, full.project_id);
        debug_assert_eq!(summary.remote_id, full.remote_id);
        debug_assert_eq!(summary.model, full.model);
        debug_assert_eq!(summary.model_options, full.model_options);
        debug_assert_eq!(summary.approval_policy, full.approval_policy);
        debug_assert_eq!(summary.reasoning_effort, full.reasoning_effort);
        debug_assert_eq!(summary.codex_fast_mode, full.codex_fast_mode);
        debug_assert_eq!(summary.sandbox_mode, full.sandbox_mode);
        debug_assert_eq!(summary.cursor_mode, full.cursor_mode);
        debug_assert_eq!(summary.claude_effort, full.claude_effort);
        debug_assert_eq!(summary.claude_approval_mode, full.claude_approval_mode);
        debug_assert_eq!(summary.gemini_approval_mode, full.gemini_approval_mode);
        debug_assert_eq!(summary.opencode_model, full.opencode_model);
        debug_assert_eq!(summary.opencode_effort, full.opencode_effort);
        debug_assert_eq!(summary.kimi_effort, full.kimi_effort);
        debug_assert_eq!(summary.kimi_current_effort, full.kimi_current_effort);
        debug_assert_eq!(summary.kimi_effort_options, full.kimi_effort_options);
        debug_assert_eq!(summary.gemini_reasoning, full.gemini_reasoning);
        debug_assert_eq!(
            summary.opencode_current_effort,
            full.opencode_current_effort
        );
        debug_assert_eq!(
            summary.opencode_effort_options,
            full.opencode_effort_options
        );
        debug_assert_eq!(summary.opencode_mode, full.opencode_mode);
        debug_assert_eq!(summary.queue_paused, full.queue_paused);
        debug_assert_eq!(summary.queue_projection_hash, full.queue_projection_hash);
        debug_assert_eq!(summary.opencode_current_mode, full.opencode_current_mode);
        debug_assert_eq!(summary.opencode_mode_options, full.opencode_mode_options);
        debug_assert_eq!(summary.external_session_id, full.external_session_id);
        debug_assert_eq!(
            summary.agent_commands_revision,
            full.agent_commands_revision
        );
        debug_assert_eq!(summary.codex_thread_state, full.codex_thread_state);
        debug_assert_eq!(
            summary.live_activity,
            bounded_live_activity_summary(&full.live_activity)
        );
        debug_assert_eq!(summary.status, full.status);
        debug_assert_eq!(summary.preview, full.preview);
        debug_assert_eq!(summary.message_count, full.message_count);
        debug_assert_eq!(summary.markers, full.markers);
        debug_assert_eq!(summary.session_mutation_stamp, full.session_mutation_stamp);
        debug_assert_eq!(summary.parent_delegation_id, full.parent_delegation_id);
        debug_assert_eq!(
            summary.mirrored_delegation_child,
            full.mirrored_delegation_child
        );
    }

    #[cfg(not(debug_assertions))]
    fn debug_assert_session_summary_matches_full_projection(
        _local_instance_id: &str,
        _record: &SessionRecord,
        _summary: &StateSessionSummary,
    ) {
    }

    /// Builds a metadata-first state snapshot with guaranteed-fresh agent readiness.
    ///
    /// The cache is refreshed (filesystem I/O) *before* locking `inner`, then
    /// the snapshot reads `cached_agent_readiness()` *under* the `inner` lock —
    /// the same path used by `commit_locked` / `publish_state_locked`.  This
    /// ensures that a `snapshot()` call at revision N uses the same cached
    /// readiness value that was published in the SSE event for revision N.
    pub(crate) fn snapshot(&self) -> StateResponse {
        self.summary_snapshot()
    }

    pub(crate) fn summary_snapshot(&self) -> StateResponse {
        let _ = self.agent_readiness_snapshot();
        let snapshot = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            self.immutable_state_snapshot_locked(&inner)
        };
        snapshot.materialize()
    }

    pub(crate) fn native_only_summary_snapshot(&self) -> StateResponse {
        filter_state_response_native_only(self.summary_snapshot())
    }

    /// Test-only full snapshot inspection helper.
    ///
    /// Production `/api/state`, action responses, and SSE state events are
    /// metadata-first. Tests that inspect retained session windows use this
    /// helper so `snapshot()` keeps the same shape in test and production.
    #[cfg(test)]
    pub(crate) fn full_snapshot(&self) -> FullStateSnapshot {
        let _ = self.agent_readiness_snapshot();
        let inner = self.inner.lock().expect("state mutex poisoned");
        self.full_snapshot_from_inner(&inner)
    }

    pub(crate) fn agent_readiness_snapshot(&self) -> Vec<AgentReadiness> {
        #[cfg(test)]
        let _readiness = self.test_api_phase_timer("readiness_total", None);
        if let Some(snapshot) = self.cached_agent_readiness_if_fresh() {
            return snapshot;
        }

        #[cfg(test)]
        let refresh_wait = self.test_api_phase_timer("readiness_refresh_mutex_wait", None);
        let _refresh_lock = self
            .agent_readiness_refresh_lock
            .lock()
            .expect("agent readiness refresh mutex poisoned");
        #[cfg(test)]
        drop(refresh_wait);
        if let Some(snapshot) = self.cached_agent_readiness_if_fresh() {
            return snapshot;
        }

        let snapshot = {
            #[cfg(test)]
            // Includes the existing probes' filesystem reads, environment
            // checks and parsing; this is not physical-I/O telemetry.
            let _probe = self.test_api_phase_timer("readiness_probe", None);
            collect_agent_readiness(&self.default_workdir)
        };
        let mut cache = self
            .agent_readiness_cache
            .write()
            .expect("agent readiness cache poisoned");
        cache.refresh_probe(snapshot);
        cache.snapshot.clone()
    }

    #[cfg(test)]
    pub(crate) fn test_api_phase_timer(
        &self,
        phase: &'static str,
        session_id: Option<&str>,
    ) -> Option<TestApiPhaseTimer> {
        let started = std::time::Instant::now();
        let sink = self
            .agent_readiness_cache
            .read()
            .expect("agent readiness cache poisoned")
            .phase_sink
            .clone()?;
        Some(TestApiPhaseTimer {
            sink,
            observation: TestApiPhaseObservation {
                phase,
                session_id: session_id.map(str::to_owned),
                thread_id: std::thread::current().id(),
                started,
                elapsed: Duration::ZERO,
            },
        })
    }

    fn cached_agent_readiness_if_fresh(&self) -> Option<Vec<AgentReadiness>> {
        let cache = self
            .agent_readiness_cache
            .read()
            .expect("agent readiness cache poisoned");
        let now = std::time::Instant::now();
        (!cache.needs_refresh(now)).then(|| cache.snapshot.clone())
    }

    pub(crate) fn cached_agent_readiness(&self) -> Vec<AgentReadiness> {
        self.agent_readiness_cache
            .read()
            .expect("agent readiness cache poisoned")
            .snapshot
            .clone()
    }

    /// Test helper for the same bounded default tail exposed by the route.
    #[cfg(test)]
    pub(crate) fn get_session(&self, session_id: &str) -> Result<SessionResponse, ApiError> {
        self.get_session_tail(session_id, SESSION_TAIL_DEFAULT_MESSAGES)
    }

    /// Returns a visible session suffix without marking the transcript fully loaded.
    pub(crate) fn get_session_tail(
        &self,
        session_id: &str,
        message_limit: usize,
    ) -> Result<SessionResponse, ApiError> {
        self.get_session_tail_with(session_id, message_limit, |target, message_limit| {
            self.request_remote_session_tail(
                target,
                message_limit,
                REMOTE_VISIBLE_SESSION_HYDRATION_TIMEOUT,
            )
        })
    }

    /// [`Self::get_session_tail`] with the owner request supplied by the
    /// caller. `request` runs only for a remote proxy whose transcript is not
    /// loaded, and its answer is validated and applied as any owner answer is.
    pub(crate) fn get_session_tail_with(
        &self,
        session_id: &str,
        message_limit: usize,
        request: impl FnOnce(
            &RemoteSessionTarget,
            usize,
        ) -> Result<(SessionResponse, RemoteRequestLease), ApiError>,
    ) -> Result<SessionResponse, ApiError> {
        let tail_limit = message_limit.min(SESSION_TAIL_HYDRATION_MAX_MESSAGES);
        let (should_hydrate_remote_proxy, needs_durable_tail) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let record = &inner.sessions[index];
            let wanted = tail_limit.min(session_message_count(record) as usize);
            (
                record.is_remote_proxy()
                    && !record.session.messages_loaded
                    && record.session.messages.is_empty(),
                // A finished delegation child keeps no resident transcript.
                !record.is_remote_proxy() && record.session.messages.len() < wanted,
            )
        };
        if needs_durable_tail {
            return self.get_durable_session_tail(session_id, tail_limit);
        }
        if should_hydrate_remote_proxy {
            let target = self
                .remote_session_target(session_id)?
                .ok_or_else(ApiError::local_session_missing)?;
            return self.fetch_remote_session_tail_target_with(
                &target,
                message_limit,
                None,
                None,
                None,
                None,
                None,
                request,
            );
        }

        #[cfg(test)]
        TEST_SESSION_TAIL_BETWEEN_LOCKS.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(ApiError::local_session_missing)?;
        let record = &inner.sessions[index];
        // A persistence pass may have trimmed a finished child between the two
        // acquisitions without moving its stamp: serve it from SQLite then.
        if !record.is_remote_proxy()
            && record.session.messages.len()
                < tail_limit.min(session_message_count(record) as usize)
        {
            drop(inner);
            return self.get_durable_session_tail(session_id, tail_limit);
        }
        let tail_start_index = Self::session_tail_start_index(record, message_limit);
        let messages_loaded = record.session.messages_loaded && tail_start_index == 0;
        Ok(SessionResponse {
            revision: inner.revision,
            session: Self::wire_session_tail_from_record(
                &self.server_instance_id,
                record,
                message_limit,
                messages_loaded,
            ),
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    /// Serves a local tail that is not wholly resident, such as a finished
    /// delegation child's, from the pinned history snapshot: resident bodies
    /// stay authoritative and the rest comes from SQLite, read off-lock. The
    /// metadata comes from the same record version, so a mutation between
    /// the read and the projection reads the window again.
    fn get_durable_session_tail(
        &self,
        session_id: &str,
        tail_limit: usize,
    ) -> Result<SessionResponse, ApiError> {
        const ATTEMPTS: usize = 3;
        for _ in 0..ATTEMPTS {
            let window = self.read_local_session_tail_window(session_id, tail_limit)?;
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let record = &inner.sessions[index];
            if record.mutation_stamp != window.session_mutation_stamp {
                continue;
            }
            let mut session = Self::wire_session_from_record(&self.server_instance_id, record);
            session.messages = window.messages.into();
            session.messages_loaded = window.start_index == 0;
            return Ok(SessionResponse {
                revision: inner.revision,
                session,
                server_instance_id: self.server_instance_id.clone(),
            });
        }
        Err(ApiError::conflict(
            "session transcript kept changing while its tail was read; refresh the session",
        ))
    }

    /// Returns one exclusive-before, ascending transcript page.
    ///
    /// Remote proxies forward the same bounded cursor query to the upstream
    /// backend; they never materialize an unbounded transcript locally.
    pub(crate) fn get_session_history(
        &self,
        session_id: &str,
        before: Option<&str>,
        after: Option<&str>,
        around: Option<usize>,
        start: Option<usize>,
        from_start: bool,
        message_limit: usize,
    ) -> Result<SessionHistoryResponse, ApiError> {
        debug_assert!((1..=SESSION_HISTORY_PAGE_MAX_MESSAGES).contains(&message_limit));
        if let Some(target) = self.remote_session_target(session_id)? {
            return self.fetch_remote_session_history_target(
                &target,
                before,
                after,
                around,
                start,
                from_start,
                message_limit,
                REMOTE_VISIBLE_SESSION_HYDRATION_TIMEOUT,
            );
        }

        let selector = SessionHistorySelector {
            before,
            after,
            around,
            start,
            from_start,
            limit: message_limit,
        };
        self.capture_local_session_history(session_id, selector)?
            .page(session_id, selector, self.server_instance_id.clone())
    }

    pub(crate) fn invalidate_agent_readiness_cache(&self) {
        let _refresh_lock = self
            .agent_readiness_refresh_lock
            .lock()
            .expect("agent readiness refresh mutex poisoned");
        self.agent_readiness_cache
            .write()
            .expect("agent readiness cache poisoned")
            .invalidated = true;
    }

    /// Returns whether a remote fallback-driven /api/state resync can be
    /// skipped because the same or a newer fallback revision was already
    /// recovered for that remote within the current event-stream lifetime.
    pub(crate) fn should_skip_remote_sse_fallback_resync(
        &self,
        remote_id: &str,
        fallback_revision: u64,
    ) -> bool {
        self.remote_sse_fallback_resynced_revision
            .lock()
            .expect("remote fallback resync mutex poisoned")
            .get(remote_id)
            .is_some_and(|last_revision| *last_revision >= fallback_revision)
    }

    pub(crate) fn should_skip_remote_sse_fallback_resync_for_bridge(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
        writer_process: Option<&Arc<()>>,
        fallback_revision: u64,
    ) -> Result<(bool, u64), ApiError> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (_proof, continuity_gen) = self.admit_remote_bridge_writer_proof_and_sync_locked(
            &mut inner,
            &remote.id,
            Some(remote),
            Some(connection),
            None,
            writer_process,
        )?;
        let continuity_gen = continuity_gen.unwrap_or_else(|| {
            connection
                .state_continuity_generation
                .load(Ordering::SeqCst)
        });
        Ok((
            self.should_skip_remote_sse_fallback_resync(&remote.id, fallback_revision),
            continuity_gen,
        ))
    }

    /// Records that a remote fallback-driven /api/state resync recovered the
    /// given fallback revision.
    pub(crate) fn note_remote_sse_fallback_resync(&self, remote_id: &str, fallback_revision: u64) {
        self.remote_sse_fallback_resynced_revision
            .lock()
            .expect("remote fallback resync mutex poisoned")
            .entry(remote_id.to_owned())
            .and_modify(|last_revision| {
                *last_revision = (*last_revision).max(fallback_revision);
            })
            .or_insert(fallback_revision);
    }

    pub(crate) fn note_remote_sse_fallback_resync_for_bridge(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
        writer_process: Option<&Arc<()>>,
        expected_continuity_generation: Option<u64>,
        fallback_revision: u64,
    ) -> Result<(), ApiError> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let _ = self.admit_remote_bridge_writer_proof_and_sync_locked(
            &mut inner,
            &remote.id,
            Some(remote),
            Some(connection),
            expected_continuity_generation,
            writer_process,
        )?;
        self.note_remote_sse_fallback_resync(&remote.id, fallback_revision);
        Ok(())
    }

    /// Clears the latest applied remote revision when event-stream continuity
    /// is lost, such as after a disconnect or restart.
    #[cfg(test)]
    pub(crate) fn clear_remote_applied_revision(&self, remote_id: &str) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let _ = self.clear_remote_applied_revision_locked(&mut inner, remote_id);
    }

    /// Locked counterpart used when settings publication must clear continuity
    /// state before releasing the same state guard.
    pub(crate) fn clear_remote_applied_revision_locked(
        &self,
        inner: &mut StateInner,
        remote_id: &str,
    ) -> bool {
        let mut cleared = inner.remote_applied_revisions.remove(remote_id).is_some();
        cleared |= inner
            .remote_snapshot_applied_revisions
            .remove(remote_id)
            .is_some();
        cleared |= inner
            .remote_session_transcript_applied_revisions
            .remove(remote_id)
            .is_some();
        cleared |= inner
            .remote_ignored_non_native_session_ids
            .remove(remote_id)
            .is_some();
        cleared |= inner
            .remote_confirmed_native_session_ids
            .remove(remote_id)
            .is_some();
        for record in &mut inner.sessions {
            if record.remote_id.as_deref() == Some(remote_id) {
                let had_active_cut = record
                    .engram
                    .remote_workdir_changed_revision
                    .is_some_and(|revision| revision != u64::MAX);
                record.engram.clear_remote_workdir_continuity();
                cleared |= had_active_cut;
            }
        }
        cleared |= self
            .remote_delta_replay_cache
            .lock()
            .expect("remote delta replay cache mutex poisoned")
            .remove_remote(remote_id);
        // Do not clear remote_delta_hydrations_in_flight here: those markers
        // are owned by RAII guards in the in-flight hydration callers. Removing
        // them during continuity cleanup would allow duplicate fetches while
        // the original request is still running.
        cleared
    }

    /// Clears remote fallback resync tracking when event-stream continuity is
    /// lost, such as after a disconnect or restart.
    pub(crate) fn clear_remote_sse_fallback_resync(&self, remote_id: &str) -> bool {
        self.remote_sse_fallback_resynced_revision
            .lock()
            .expect("remote fallback resync mutex poisoned")
            .remove(remote_id)
            .is_some()
    }

    /// Clears bridge continuity only while that exact route and connection
    /// still own the remote id. The application-state guard linearizes this
    /// cleanup against settings publication, preventing a retiring worker from
    /// erasing watermarks established by its replacement.
    #[cfg(test)]
    pub(crate) fn clear_remote_bridge_continuity_if_current(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
    ) -> bool {
        self.clear_remote_bridge_continuity_if_current_for_writer(remote, connection, None)
    }

    /// Child-token-fenced bridge continuity cleanup. Linearizes against both
    /// settings publication (via `StateInner`) and same-route SSH child
    /// replacement (via leaf `connection.current_writer_process`) so a
    /// superseded child's unwinding bridge never clears watermarks or advances
    /// `state_continuity_generation` for a live replacement child.
    pub(crate) fn clear_remote_bridge_continuity_if_current_for_writer(
        &self,
        remote: &RemoteConfig,
        connection: &RemoteConnection,
        expected_writer_process: Option<&Arc<()>>,
    ) -> bool {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if self
            .ensure_remote_apply_authority_locked(&inner, remote, Some(connection))
            .is_err()
        {
            return false;
        }
        let current = connection
            .current_writer_process
            .lock()
            .expect("remote writer process mutex poisoned");
        let owns_cleanup = match expected_writer_process {
            Some(expected) => current
                .as_ref()
                .is_none_or(|installed| installed.matches_writer_process(expected)),
            None => current.is_none(),
        };
        if !owns_cleanup {
            return true;
        }
        let cleared_revision = self.clear_remote_applied_revision_locked(&mut inner, &remote.id);
        let cleared_fallback = self.clear_remote_sse_fallback_resync(&remote.id);
        if cleared_revision || cleared_fallback {
            let next_gen = connection
                .state_continuity_generation
                .fetch_add(1, Ordering::SeqCst)
                + 1;
            connection
                .synced_continuity_generation
                .store(next_gen, Ordering::SeqCst);
        } else {
            let current_gen = connection
                .state_continuity_generation
                .load(Ordering::SeqCst);
            connection
                .synced_continuity_generation
                .store(current_gen, Ordering::SeqCst);
        }
        true
    }

    #[cfg(not(test))]
    pub(crate) fn spawn_workspace_file_watcher(&self) {
        let state = self.clone();
        std::thread::Builder::new()
            .name("termal-file-watch".to_owned())
            .spawn(move || run_workspace_file_watcher(state))
            .expect("failed to spawn file watcher thread");
    }

    /// Builds a snapshot using the latest cached agent readiness **without refreshing**.
    ///
    /// This is the hot-path builder used inside `commit_locked` / `publish_state_locked`
    /// where the `inner` mutex is held and filesystem I/O is not safe.  Callers that
    /// need guaranteed-fresh readiness (e.g. after an explicit cache invalidation) should
    /// drop the `inner` lock and use [`snapshot()`](Self::snapshot) instead.
    ///
    /// **Design tradeoff:** after the cache TTL expires, mutation paths through
    /// `commit_locked` will publish SSE events with stale readiness until a
    /// [`snapshot()`](Self::snapshot) call (e.g. `GET /api/state`, SSE reconnect)
    /// refreshes the cache.  This staleness can span multiple revisions — it is
    /// not bounded to a single mutation cycle.  This is acceptable because agent
    /// readiness changes only when CLI tools are installed or removed (extremely
    /// rare during an active session), and any `snapshot()` call refreshes the
    /// cache as a side effect even when the frontend drops the response, so the
    /// following mutation carries the fresh value.  Paths where freshness matters
    /// (`create_session`, `update_app_settings`) pre-refresh the cache before
    /// entering the critical section.
    pub(crate) fn snapshot_from_inner(&self, inner: &StateInner) -> StateResponse {
        self.snapshot_from_inner_with_agent_readiness(inner, self.cached_agent_readiness())
    }

    #[cfg(test)]
    pub(crate) fn pending_engram_mcp_revocation_session_ids(inner: &StateInner) -> Vec<String> {
        Self::pending_engram_mcp_revocation_session_ids_from(inner.sessions.iter())
    }

    pub(crate) fn pending_engram_mcp_revocation_session_ids_from<'a>(
        records: impl Iterator<Item = &'a SessionRecord>,
    ) -> Vec<String> {
        let mut session_ids = records
            .filter(|record| record.engram_mcp_revocation_pending)
            .map(|record| record.session.id.clone())
            .collect::<Vec<_>>();
        session_ids.sort();
        session_ids
    }

    pub(crate) fn queue_pause_reasons_from<'a>(
        records: impl Iterator<Item = &'a SessionRecord>,
    ) -> BTreeMap<String, QueuePauseReason> {
        records
            .filter(|record| !record.hidden && record.orchestrator_auto_dispatch_blocked)
            .filter_map(|record| {
                record
                    .queue_pause_reason
                    .clone()
                    .map(|reason| (record.session.id.clone(), reason))
            })
            .collect()
    }

    fn snapshot_from_inner_with_agent_readiness(
        &self,
        inner: &StateInner,
        agent_readiness: Vec<AgentReadiness>,
    ) -> StateResponse {
        #[cfg(test)]
        {
            let hook = inner
                .state_projection_cache
                .lock()
                .unwrap()
                .before_materialize
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        #[cfg(test)]
        observe_state_snapshot_projection_for_test();
        let sessions = inner
            .sessions
            .iter()
            .filter(|record| !record.hidden)
            .map(|record| Self::wire_session_summary_from_record(&self.server_instance_id, record))
            .collect();
        self.snapshot_header_from_inner(inner, agent_readiness, sessions)
    }

    pub(crate) fn snapshot_header_from_inner(
        &self,
        inner: &StateInner,
        agent_readiness: Vec<AgentReadiness>,
        sessions: Vec<StateSessionSummary>,
    ) -> StateResponse {
        let mut header =
            self.snapshot_header_without_session_scans(inner, agent_readiness, sessions);
        header.queue_pause_reasons = Self::queue_pause_reasons_from(inner.sessions.iter());
        header.pending_engram_mcp_revocation_session_ids =
            Self::pending_engram_mcp_revocation_session_ids_from(inner.sessions.iter());
        header
    }

    /// The header without its two session-derived fields. An immutable cut
    /// fills them from its captured rows after StateInner is released.
    pub(crate) fn snapshot_header_without_session_scans(
        &self,
        inner: &StateInner,
        agent_readiness: Vec<AgentReadiness>,
        mut sessions: Vec<StateSessionSummary>,
    ) -> StateResponse {
        let projection = self.test_run_history_projection_locked(inner);
        for session in &mut sessions {
            session.test_run_activity =
                SessionTestRunActivitySnapshot::captured(projection.clone(), &session.id);
        }
        let mirrored_delegation_child_ids = mirrored_delegation_child_ids(&sessions)
            .map(str::to_owned)
            .collect();
        StateResponse {
            remote_transport_statuses: self.remote_registry.transport_statuses(),
            revision: inner.revision,
            server_instance_id: self.server_instance_id.clone(),
            codex: inner.codex.clone(),
            agent_readiness,
            preferences: inner.preferences.clone(),
            projects: inner.projects.clone(),
            orchestrators: inner.orchestrator_instances.clone(),
            workspaces: collect_workspace_layout_summaries(inner.workspace_layouts.values()),
            sessions,
            mirrored_delegation_child_ids,
            queue_pause_reasons: BTreeMap::new(),
            delegations: inner
                .delegations
                .iter()
                .map(delegation_state_summary_from_record)
                .collect(),
            delegation_waits: inner.delegation_waits.clone(),
            test_run_overview: TestRunOverviewSnapshot::captured(projection),
            test_run_waits: inner.test_run_waits.clone(),
            pending_engram_mcp_revocation_session_ids: Vec::new(),
        }
    }

    #[cfg(test)]
    fn full_snapshot_from_inner(&self, inner: &StateInner) -> FullStateSnapshot {
        self.full_snapshot_from_inner_with_agent_readiness(inner, self.cached_agent_readiness())
    }

    #[cfg(test)]
    fn full_snapshot_from_inner_with_agent_readiness(
        &self,
        inner: &StateInner,
        agent_readiness: Vec<AgentReadiness>,
    ) -> FullStateSnapshot {
        FullStateSnapshot {
            revision: inner.revision,
            server_instance_id: self.server_instance_id.clone(),
            codex: inner.codex.clone(),
            agent_readiness,
            preferences: inner.preferences.clone(),
            projects: inner.projects.clone(),
            orchestrators: inner.orchestrator_instances.clone(),
            workspaces: collect_workspace_layout_summaries(inner.workspace_layouts.values()),
            sessions: inner
                .sessions
                .iter()
                .filter(|record| !record.hidden)
                .map(|record| Self::wire_session_from_record(&self.server_instance_id, record))
                .collect(),
            delegations: inner
                .delegations
                .iter()
                .map(delegation_state_summary_from_record)
                .collect(),
            delegation_waits: inner.delegation_waits.clone(),
            pending_engram_mcp_revocation_session_ids:
                Self::pending_engram_mcp_revocation_session_ids(inner),
        }
    }

    /// Returns the classification context for a Claude control request —
    /// the effective approval mode and whether the session is a delegation
    /// child — read under a single state lock so the attendedness policy
    /// (`claude_question_is_unattended`) never sees a torn pair.
    pub(crate) fn claude_control_request_context(
        &self,
        session_id: &str,
    ) -> Result<(ClaudeApprovalMode, bool)> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        let session = &inner.sessions[index].session;
        Ok((
            session
                .claude_approval_mode
                .unwrap_or_else(default_claude_approval_mode),
            session.parent_delegation_id.is_some(),
        ))
    }

    /// Reads the effective Cursor mode for tests without reader admission.
    #[cfg(test)]
    pub(crate) fn cursor_mode(&self, session_id: &str) -> Result<CursorMode> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        Ok(inner.sessions[index]
            .session
            .cursor_mode
            .unwrap_or_else(default_cursor_mode))
    }

    /// Compares the session's current `SessionRuntime` handle against
    /// an expected `RuntimeToken`. Used by the `_if_runtime_matches`
    /// guard wrappers in `turn_lifecycle.rs` to drop stray events
    /// from torn-down runtimes (see `session/runtime.rs` for the
    /// token lifecycle).
    pub(crate) fn session_matches_runtime_token(
        &self,
        session_id: &str,
        token: &RuntimeToken,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .and_then(|index| inner.sessions.get(index))
            .is_some_and(|record| record.runtime.matches_runtime_token(token))
    }
}
