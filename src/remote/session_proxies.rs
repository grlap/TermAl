// Remote session action proxies — forward session-scoped mutations
// to the remote backend that owns the real record.
//
// Every method here follows the same three-step shape (the
// "uniform remote session proxy" pattern documented in
// `routes.rs`):
//
// 1. Resolve the local proxy session id to a `RemoteSessionTarget`
//    (`remote_id` + `remote_session_id`); bad_request if the
//    session isn't remote-bound.
// 2. Forward the call to the remote's matching endpoint via one of
//    the `remote_get/post/put_json*` helpers in `routes.rs`.
// 3. Fold the returned `StateResponse` back into local state via
//    `sync_remote_state_for_target`, then return `self.snapshot()`.
//
// Covered routes:
//
// - `proxy_remote_session_settings` — PUTs
//   `UpdateSessionSettingsRequest` to update the remote session's
//   per-session preferences.
// - `proxy_remote_refresh_session_model_options` — asks the remote
//   to re-read the list of models available to the session.
// - `proxy_remote_turn_dispatch` — forwards a `send_message`
//   payload + attachments to the remote's turn dispatcher.
// - `proxy_remote_cancel_queued_prompt` — cancels the queued
//   prompt at `message_id` on the remote.
// - `proxy_remote_stop_session` / `proxy_remote_kill_session` — the
//   graceful and hard-kill variants respectively.
// - `proxy_remote_update_approval` — answers a pending approval
//   with the user's decision.
// - `proxy_remote_submit_user_input` /
//   `proxy_remote_submit_codex_mcp_elicitation` /
//   `proxy_remote_submit_codex_app_request` — forward the three
//   Codex-specific answer-back submission paths.
// - `proxy_remote_list_agent_commands` /
//   `proxy_remote_list_codex_mcp_servers` /
//   `proxy_remote_search_instructions` — the read-side
//   proxies that don't mutate remote state (pure GETs, no
//   sync_remote_state_for_target call).

use crate::acp::GEMINI_MODEL_REFRESH_TIMEOUT;
use crate::delegations::{DelegationWaitRefresh, refresh_delegation_waits_locked};
use crate::engram::source::{
    SOURCE_OBSERVATION_DELETE_RETAINED, retain_source_observation_removal_locked,
    source_observation_removal_blocker, source_observation_removal_set,
};
use crate::kimi::KIMI_MODEL_REFRESH_TIMEOUT;
use crate::remote::encode_uri_component;
use crate::remote::{REMOTE_REQUEST_TIMEOUT, REMOTE_SESSION_SETTINGS_TIMEOUT, RemoteRequestLease};
use crate::remote::{
    RemoteSnapshotApplyMode, apply_remote_state_if_newer_locked,
    remove_remote_proxy_session_with_writer_mark_locked,
};
use crate::state::AppState;
use crate::wire::{
    Agent, AgentCommandsResponse, ApiError, ApprovalDecision, CodexMcpServersResponse,
    ExplicitPromptOrigin, InstructionSearchResponse, McpElicitationAction,
    ResolveAgentCommandRequest, ResolveAgentCommandResponse, ResumeQueueRequest,
    SendMessageRequest, StateResponse, UpdateSessionSettingsRequest,
};
use anyhow::Result;
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

pub(crate) fn remote_model_refresh_timeout(agent: Agent) -> Duration {
    if agent == Agent::Kimi {
        KIMI_MODEL_REFRESH_TIMEOUT + Duration::from_secs(5)
    } else if agent == Agent::Gemini {
        GEMINI_MODEL_REFRESH_TIMEOUT + Duration::from_secs(5)
    } else {
        REMOTE_REQUEST_TIMEOUT
    }
}

impl AppState {
    pub(crate) fn proxy_remote_session_settings(
        &self,
        session_id: &str,
        request: UpdateSessionSettingsRequest,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        // Serialize the wire request itself instead of maintaining a second
        // hand-written field allowlist here. New settings must proxy unchanged.
        let body = serde_json::to_value(request).map_err(|err| {
            ApiError::internal(format!("failed to encode remote session settings: {err}"))
        })?;
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_timeout_and_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/settings",
                    encode_uri_component(&target.remote_session_id)
                ),
                &[],
                Some(body),
                REMOTE_SESSION_SETTINGS_TIMEOUT,
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_refresh_session_model_options(
        &self,
        session_id: &str,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let timeout = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            remote_model_refresh_timeout(inner.sessions[index].session.agent)
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_timeout_and_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/model-options/refresh",
                    encode_uri_component(&target.remote_session_id)
                ),
                &[],
                None,
                timeout,
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_turn_dispatch(
        &self,
        session_id: &str,
        request: SendMessageRequest,
    ) -> Result<(), ApiError> {
        self.proxy_remote_turn_dispatch_with_origin(session_id, request, None)
    }

    pub(crate) fn proxy_remote_turn_dispatch_with_origin(
        &self,
        session_id: &str,
        request: SendMessageRequest,
        origin: Option<ExplicitPromptOrigin>,
    ) -> Result<(), ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/messages",
                    encode_uri_component(&target.remote_session_id)
                ),
                &[],
                Some(json!({
                    "text": request.text,
                    "expandedText": request.expanded_text,
                    "attachments": request.attachments,
                    "origin": origin,
                })),
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(())
    }

    pub(crate) fn proxy_remote_cancel_queued_prompt(
        &self,
        session_id: &str,
        prompt_id: &str,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/queued-prompts/{}/cancel",
                    encode_uri_component(&target.remote_session_id),
                    encode_uri_component(prompt_id)
                ),
                &[],
                None,
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_resume_session_queue(
        &self,
        session_id: &str,
    ) -> Result<StateResponse, ApiError> {
        self.proxy_remote_resume_session_queue_with_request(session_id, None)
    }

    pub(crate) fn proxy_remote_resume_session_queue_with_request(
        &self,
        session_id: &str,
        mut request: Option<ResumeQueueRequest>,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        if let Some(selection) = request
            .as_mut()
            .and_then(|request| request.human_choice.as_mut())
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_visible_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &inner.sessions[index];
            let same_target =
                record
                    .remote_proxy_identity()
                    .ok()
                    .flatten()
                    .is_some_and(|(remote, session)| {
                        remote == target.remote.id && session == target.remote_session_id
                    });
            if !same_target
                || record.mutation_stamp != selection.session_mutation_stamp
                || !record
                    .session
                    .pending_prompts
                    .first()
                    .is_some_and(|prompt| {
                        serde_json::to_value(prompt).ok()
                            == serde_json::to_value(&selection.prompt).ok()
                    })
            {
                return Err(ApiError::conflict(
                    "the selected remote queue changed; refresh before resuming",
                ));
            }
            // The UI selected our local projection. Preserve its exact cached
            // content, but qualify it upstream with the stamp that arrived
            // with that same remote projection, never our independent counter.
            selection.session_mutation_stamp =
                record.session.session_mutation_stamp.ok_or_else(|| {
                    ApiError::conflict(
                        "the remote queue has no mutation version; refresh before resuming",
                    )
                })?;
        }
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/queue/resume",
                    encode_uri_component(&target.remote_session_id)
                ),
                &[],
                request.map(|request| json!(request)),
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_stop_session(
        &self,
        session_id: &str,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/stop",
                    encode_uri_component(&target.remote_session_id)
                ),
                &[],
                None,
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    /// Unlike sibling session-state proxies, `kill` removes the local
    /// `SessionRecord` on success in addition to applying the returned
    /// `StateResponse`, since the remote session no longer exists after
    /// this call.
    pub(crate) fn proxy_remote_kill_session(
        &self,
        session_id: &str,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        self.prepare_source_observation_delete(session_id, false)?;
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/kill",
                    encode_uri_component(&target.remote_session_id)
                ),
                &[],
                None,
            )?;
        let mut writer_workdirs = self.prepare_engram_remote_kill_writers(
            &target.remote.id,
            &target.local_session_id,
            &target.remote_session_id,
            &remote_state,
            response_lease.writer_process.as_ref(),
        );
        let (snapshot, revision, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let admitted_proof =
                self.admit_remote_request_writer_proof_locked(&mut inner, &response_lease)?;
            writer_workdirs.set_admitted_foreign_proof(admitted_proof);
            let sessions = source_observation_removal_set(&inner, session_id);
            if let Some(blocker) = source_observation_removal_blocker(&inner, &sessions) {
                retain_source_observation_removal_locked(&mut inner, &sessions);
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!(
                        "Session retained; source tracking persistence is uncertain: {error:#}"
                    ))
                })?;
                return Err(ApiError::conflict(format!(
                    "{SOURCE_OBSERVATION_DELETE_RETAINED} Affected session: {blocker}."
                )));
            }
            self.retry_remote_delta_persist_if_dirty_locked(&mut inner)
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to retry dirty remote session persistence: {err:#}"
                    ))
                })?;
            let applied_remote_revision = apply_remote_state_if_newer_locked(
                &mut inner,
                &target.remote.id,
                &remote_state,
                Some(&target.remote_session_id),
                RemoteSnapshotApplyMode::GateBySnapshotRevision,
                &writer_workdirs,
            )
            .is_applied();
            let removed = if let Some(index) = inner.find_session_index(&target.local_session_id) {
                remove_remote_proxy_session_with_writer_mark_locked(
                    &mut inner,
                    index,
                    &writer_workdirs,
                )
            } else {
                false
            };
            let wait_refresh = if removed {
                refresh_delegation_waits_locked(&mut inner)
            } else {
                DelegationWaitRefresh::default()
            };
            if applied_remote_revision {
                inner.note_remote_applied_revision(&target.remote.id, remote_state.revision);
            }
            let revision = if applied_remote_revision || removed || wait_refresh.did_mutate() {
                Some(
                    self.commit_remote_localization_locked(&mut inner)
                        .map_err(|err| {
                            ApiError::internal(format!(
                                "failed to persist remote session removal: {err:#}"
                            ))
                        })?,
                )
            } else {
                None
            };
            if let Some(revision) = revision {
                if wait_refresh.did_mutate() {
                    self.publish_delegation_wait_consumed_deltas(
                        &inner,
                        revision,
                        &wait_refresh.consumed_waits,
                    );
                }
            }
            (self.snapshot_from_inner(&inner), revision, wait_refresh)
        };
        if let Some(revision) = revision {
            self.dispatch_delegation_wait_resumes(revision, wait_refresh.dispatch_parents);
        }
        Ok(snapshot)
    }

    pub(crate) fn proxy_remote_update_approval(
        &self,
        session_id: &str,
        message_id: &str,
        decision: ApprovalDecision,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/approvals/{}",
                    encode_uri_component(&target.remote_session_id),
                    encode_uri_component(message_id)
                ),
                &[],
                Some(json!({ "decision": decision })),
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_submit_user_input(
        &self,
        session_id: &str,
        message_id: &str,
        answers: BTreeMap<String, Vec<String>>,
        declined: bool,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/user-input/{}",
                    encode_uri_component(&target.remote_session_id),
                    encode_uri_component(message_id)
                ),
                &[],
                Some(json!({ "answers": answers, "declined": declined })),
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_submit_codex_mcp_elicitation(
        &self,
        session_id: &str,
        message_id: &str,
        action: McpElicitationAction,
        content: Option<Value>,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/mcp-elicitation/{}",
                    encode_uri_component(&target.remote_session_id),
                    encode_uri_component(message_id)
                ),
                &[],
                Some(json!({
                    "action": action,
                    "content": content,
                })),
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_submit_codex_app_request(
        &self,
        session_id: &str,
        message_id: &str,
        result: Value,
    ) -> Result<StateResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let (remote_state, response_lease): (StateResponse, RemoteRequestLease) =
            self.remote_registry.request_state_with_lease(
                &target.remote,
                Method::POST,
                &format!(
                    "/api/sessions/{}/codex/requests/{}",
                    encode_uri_component(&target.remote_session_id),
                    encode_uri_component(message_id)
                ),
                &[],
                Some(json!({ "result": result })),
            )?;
        self.sync_remote_state_for_target(&target, remote_state, &response_lease)?;
        Ok(self.snapshot())
    }

    pub(crate) fn proxy_remote_list_agent_commands(
        &self,
        session_id: &str,
    ) -> Result<AgentCommandsResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        self.remote_registry.request_json(
            &target.remote,
            Method::GET,
            &format!(
                "/api/sessions/{}/agent-commands",
                encode_uri_component(&target.remote_session_id)
            ),
            &[],
            None,
        )
    }

    pub(crate) fn proxy_remote_list_codex_mcp_servers(
        &self,
        session_id: &str,
    ) -> Result<CodexMcpServersResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        self.remote_registry.request_json(
            &target.remote,
            Method::GET,
            &format!(
                "/api/sessions/{}/codex/mcp-servers",
                encode_uri_component(&target.remote_session_id)
            ),
            &[],
            None,
        )
    }

    pub(crate) fn proxy_remote_resolve_agent_command(
        &self,
        session_id: &str,
        command_name: &str,
        request: ResolveAgentCommandRequest,
    ) -> Result<ResolveAgentCommandResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        let body = serde_json::to_value(request).map_err(|err| {
            ApiError::internal(format!(
                "failed to encode agent command resolve request: {err}"
            ))
        })?;
        self.remote_registry.request_json(
            &target.remote,
            Method::POST,
            &format!(
                "/api/sessions/{}/agent-commands/{}/resolve",
                encode_uri_component(&target.remote_session_id),
                encode_uri_component(command_name)
            ),
            &[],
            Some(body),
        )
    }

    pub(crate) fn proxy_remote_search_instructions(
        &self,
        session_id: &str,
        query: &str,
    ) -> Result<InstructionSearchResponse, ApiError> {
        let Some(target) = self.remote_session_target(session_id)? else {
            return Err(ApiError::bad_request("session is not assigned to a remote"));
        };
        self.remote_registry.request_json(
            &target.remote,
            Method::GET,
            "/api/instructions/search",
            &[
                ("q".to_owned(), query.to_owned()),
                ("sessionId".to_owned(), target.remote_session_id),
            ],
            None,
        )
    }
}
