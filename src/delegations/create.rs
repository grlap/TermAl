// Creating a delegation: the request's validation, agent admission,
// capacity and depth limits, and the child session it starts.
// Owns: `create_delegation_with_evaluation_target` and what it checks before
// a record exists. Does not own the child's prompt text (prompt.rs), the
// worktree a writable child gets (isolated_worktree.rs), what a running
// child may do (read_only_gate.rs) or anything after the child has started.
// New file, split from delegations.rs.

#[cfg(test)]
use crate::acceptance::acceptance_test_before_attempt_install;
use crate::acceptance::{
    AcceptanceEvaluationAttemptHistory, AcceptanceEvaluationSubmitAuthority,
    AcceptanceEvaluationTargetSeed, AcceptanceEvidenceRecovery, AcceptanceRejectedCheckSelection,
    AcceptanceRetiredCheckSnapshot, acceptance_evaluation_attempt_prompt,
    acceptance_evaluation_ordinal_key, acceptance_evaluation_spawn_admission_locked,
    next_acceptance_attempt_sequence,
};
use crate::api::TurnDispatchDeliveryOutcome;
#[cfg(test)]
use crate::delegations::TEST_CANCEL_DELEGATION_BEFORE_START_PROMPT;
use crate::delegations::isolated_worktree::{
    IsolatedWorktreeCleanupGuard, prepare_isolated_delegation_worktree,
};
use crate::delegations::lifecycle::delegation_is_terminal;
#[cfg(test)]
use crate::delegations::lifecycle::mark_delegation_canceled_locked;
use crate::delegations::prompt::{
    build_delegation_prompt, configure_delegation_child_prompt_settings,
};
use crate::delegations::refresh::add_parent_delegation_card_locked;
use crate::delegations::result_view::delegation_summary_from_record;
use crate::delegations::worker::validate_worker_write_policy;
use crate::delegations::{
    DELEGATION_NO_LONGER_STARTABLE_MESSAGE, MAX_DELEGATION_CWD_CHARS, MAX_DELEGATION_DEPTH,
    MAX_DELEGATION_MODEL_CHARS, MAX_DELEGATION_PROMPT_BYTES, MAX_DELEGATION_TITLE_CHARS,
    MAX_RUNNING_DELEGATIONS_FOR_READ_ONLY_REVIEWER, MAX_RUNNING_DELEGATIONS_PER_PARENT,
};
use crate::engram_source_observation_removal::SOURCE_OBSERVATION_DELETE_RETAINED;
use crate::opencode::normalize_opencode_model;
use crate::paths::{normalize_optional_identifier, path_contains, resolve_session_workdir};
use crate::state::{AppState, StateInner};
use crate::turns::{LOCAL_REMOTE_ID, stamp_now};
use crate::wire::{
    AcceptanceEvaluationMode, Agent, ApiError, CreateDelegationRequest, DelegationAttemptState,
    DelegationMode, DelegationRecord, DelegationResponse, DelegationStatus, DelegationWritePolicy,
    DeltaEvent,
};
use anyhow::Result;
use axum::http::StatusCode;
use std::collections::HashSet;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex};

pub(crate) const OPENCODE_READ_ONLY_DELEGATION_ERROR: &str = "OpenCode delegations do not support writePolicy `readOnly`; use `isolatedWorktree` for bounded writable work";
pub(crate) const ACP_REVIEWER_DELEGATION_ERROR: &str = "reviewer mode requires Claude, Codex or Kimi because Cursor, Gemini and OpenCode permission requests do not provide an authenticated MCP tool identity; for those agents pass mode `explorer` with a supported write policy";
const ACP_EVALUATOR_DELEGATION_ERROR: &str = "acceptance evaluators require Claude or Codex because ACP permission requests do not provide an authenticated MCP tool identity; pass agent `Claude` or `Codex`";
const EVALUATOR_DELEGATION_HOST_ONLY_ERROR: &str = "evaluator delegations are created only by an acceptance evaluation request (`termal_evaluate_acceptance` or POST /api/sessions/{id}/acceptance-evaluations), never by a delegation create request";

impl AppState {
    pub(crate) fn create_read_only_delegation(
        &self,
        parent_session_id: &str,
        request: CreateDelegationRequest,
    ) -> Result<DelegationResponse, ApiError> {
        self.create_delegation_with_evaluation_target(parent_session_id, request, None, None, None)
    }

    /// The one creation path. `evaluation` is supplied only by the host's
    /// acceptance-evaluation request; a caller-built request can never carry
    /// one, which is what keeps evaluator mode host-created.
    pub(crate) fn create_delegation_with_evaluation_target(
        &self,
        parent_session_id: &str,
        request: CreateDelegationRequest,
        evaluation: Option<AcceptanceEvaluationTargetSeed>,
        rejected_selection: Option<&AcceptanceRejectedCheckSelection>,
        retired_snapshot: Option<&AcceptanceRetiredCheckSnapshot>,
    ) -> Result<DelegationResponse, ApiError> {
        self.inner
            .lock()
            .expect("state mutex poisoned")
            .require_delegation_inventory()?;
        let parent_session_id = normalize_optional_identifier(Some(parent_session_id))
            .ok_or_else(|| ApiError::bad_request("parent session id is required"))?
            .to_owned();
        let prompt = request.prompt.trim();
        if prompt.is_empty() {
            return Err(ApiError::bad_request("delegation prompt cannot be empty"));
        }
        if prompt.len() > MAX_DELEGATION_PROMPT_BYTES {
            return Err(ApiError::bad_request(format!(
                "delegation prompt must be at most {} bytes",
                MAX_DELEGATION_PROMPT_BYTES
            )));
        }
        let title = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| "Delegated review".to_owned());
        if title.chars().count() > MAX_DELEGATION_TITLE_CHARS {
            return Err(ApiError::bad_request(format!(
                "delegation title must be at most {} characters",
                MAX_DELEGATION_TITLE_CHARS
            )));
        }
        let model = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if model
            .as_deref()
            .is_some_and(|value| value.chars().count() > MAX_DELEGATION_MODEL_CHARS)
        {
            return Err(ApiError::bad_request(format!(
                "delegation model must be at most {} characters",
                MAX_DELEGATION_MODEL_CHARS
            )));
        }
        let mode = request.mode.unwrap_or(DelegationMode::Reviewer);
        let requested_write_policy = request
            .write_policy
            .unwrap_or(DelegationWritePolicy::ReadOnly);
        if mode == DelegationMode::Evaluator && evaluation.is_none() {
            return Err(ApiError::bad_request(EVALUATOR_DELEGATION_HOST_ONLY_ERROR));
        }
        if mode != DelegationMode::Evaluator && evaluation.is_some() {
            return Err(ApiError::internal(
                "an evaluation target was supplied for a non-evaluator delegation",
            ));
        }
        if mode == DelegationMode::Evaluator
            && requested_write_policy != DelegationWritePolicy::ReadOnly
        {
            return Err(ApiError::bad_request(
                "evaluator delegations are always writePolicy `readOnly`",
            ));
        }
        if matches!(
            requested_write_policy,
            DelegationWritePolicy::SharedWorktree { .. }
        ) {
            return Err(ApiError::from_status(
                StatusCode::NOT_IMPLEMENTED,
                "sharedWorktree delegation write policy is not implemented yet",
            ));
        }
        validate_worker_write_policy(mode, &requested_write_policy)?;
        let delegation_id = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.next_delegation_id()
        };

        let (parent_workdir, parent_project_id, parent_agent, parent_is_remote_backed) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let parent_index = inner
                .find_visible_session_index(&parent_session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            let parent_record = &inner.sessions[parent_index];
            if parent_record.engram.observation_delete_requested {
                return Err(ApiError::conflict(SOURCE_OBSERVATION_DELETE_RETAINED));
            }
            let parent = &parent_record.session;
            let parent_remote_identity = parent_record.remote_proxy_identity().map_err(|err| {
                ApiError::internal(format!("invalid parent session proxy: {err:#}"))
            })?;
            (
                parent.workdir.clone(),
                parent.project_id.clone(),
                parent.agent,
                parent_remote_identity.is_some(),
            )
        };
        if parent_is_remote_backed {
            return Err(ApiError::from_status(
                StatusCode::NOT_IMPLEMENTED,
                "delegations for remote-backed sessions are not implemented in Phase 1",
            ));
        }

        let requested_cwd = request
            .cwd
            .as_deref()
            .map(|cwd| {
                validate_delegation_cwd_input(cwd)?;
                resolve_session_workdir(cwd)
            })
            .transpose()?;
        let source_cwd = requested_cwd.unwrap_or(parent_workdir);
        if let Some(project_id) = parent_project_id.as_deref() {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let project = inner
                .find_project(project_id)
                .ok_or_else(|| ApiError::bad_request(format!("unknown project `{project_id}`")))?;
            if project.remote_id != LOCAL_REMOTE_ID {
                return Err(ApiError::from_status(
                    StatusCode::NOT_IMPLEMENTED,
                    "delegations for remote-backed projects are not implemented in Phase 1",
                ));
            }
            if !path_contains(&project.root_path, FsPath::new(&source_cwd)) {
                return Err(ApiError::bad_request(format!(
                    "delegation cwd `{source_cwd}` must stay inside project `{}`",
                    project.name
                )));
            }
        }

        let agent = request.agent.unwrap_or(parent_agent);
        validate_delegation_agent_admission(agent, mode, &requested_write_policy)?;
        // OpenCode model ingress: the generic delegation length check above
        // runs before `agent` is known, so it cannot apply the agent-specific
        // contract. Normalize here — the only point where both the requested
        // model and the resolved agent are in scope — so a delegation child
        // can never be created or persisted with a model string that
        // `create_session`, app defaults, and session settings would all
        // reject. Inherited parent models flow through the same gate.
        let model = match model {
            Some(model) if agent.supports_opencode_settings() => Some(
                normalize_opencode_model(&model)
                    .map_err(|err| ApiError::bad_request(err.to_string()))?,
            ),
            model => model,
        };
        let has_test_runtime_override = {
            #[cfg(test)]
            {
                agent
                    .acp_runtime()
                    .is_some_and(|acp_agent| self.has_test_acp_runtime_override(acp_agent))
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !has_test_runtime_override {
            self.validate_agent_session_setup_for_state(agent, &source_cwd)
                .map_err(ApiError::bad_request)?;
        }

        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_visible_session_index(&parent_session_id)
                .ok_or_else(ApiError::local_session_missing)?;
            ensure_delegation_capacity(&inner, &parent_session_id, mode, &requested_write_policy)?;
            if delegation_depth_for_parent(&inner, &parent_session_id) >= MAX_DELEGATION_DEPTH {
                return Err(ApiError::conflict(format!(
                    "delegation nesting depth is limited to {MAX_DELEGATION_DEPTH}"
                )));
            }
        }

        let mut isolated_worktree_cleanup_guard: Option<IsolatedWorktreeCleanupGuard> = None;
        let (cwd, child_project_id, write_policy, base_revision) = match requested_write_policy {
            DelegationWritePolicy::ReadOnly => (
                source_cwd.clone(),
                parent_project_id.clone(),
                DelegationWritePolicy::ReadOnly,
                None,
            ),
            DelegationWritePolicy::SharedWorktree { .. } => unreachable!(
                "sharedWorktree policy should be rejected before workspace preparation"
            ),
            DelegationWritePolicy::IsolatedWorktree {
                owned_paths,
                worktree_path,
                base,
            } => {
                let prepared = prepare_isolated_delegation_worktree(
                    &source_cwd,
                    worktree_path.as_deref(),
                    &delegation_id,
                    (mode == DelegationMode::Worker).then_some(base.as_deref().unwrap_or("HEAD")),
                )?;
                isolated_worktree_cleanup_guard = Some(IsolatedWorktreeCleanupGuard::new(
                    FsPath::new(&prepared.source_repo_root),
                    FsPath::new(&prepared.worktree_root),
                ));
                (
                    prepared.child_cwd,
                    None,
                    DelegationWritePolicy::IsolatedWorktree {
                        owned_paths,
                        worktree_path: Some(prepared.worktree_root),
                        base,
                    },
                    prepared.base_revision,
                )
            }
        };
        self.invalidate_agent_readiness_cache();
        let _ = self.agent_readiness_snapshot();

        #[cfg(test)]
        if evaluation.is_some() {
            acceptance_test_before_attempt_install(false);
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let parent_index = inner
            .find_visible_session_index(&parent_session_id)
            .ok_or_else(ApiError::local_session_missing)?;
        if inner.sessions[parent_index]
            .engram
            .observation_delete_requested
        {
            return Err(ApiError::conflict(SOURCE_OBSERVATION_DELETE_RETAINED));
        }
        if inner.sessions[parent_index].session.project_id != parent_project_id {
            return Err(ApiError::conflict(
                "parent project changed during delegation commissioning",
            ));
        }
        ensure_delegation_capacity(&inner, &parent_session_id, mode, &write_policy)?;
        if delegation_depth_for_parent(&inner, &parent_session_id) >= MAX_DELEGATION_DEPTH {
            return Err(ApiError::conflict(format!(
                "delegation nesting depth is limited to {MAX_DELEGATION_DEPTH}"
            )));
        }
        // Same lock as the insert below: the store the brief was read from is
        // still the project's, and no other evaluator of the task is active.
        if let Some(seed) = evaluation.as_ref() {
            acceptance_evaluation_spawn_admission_locked(&inner, &parent_session_id, seed)?;
            if let Some(snapshot) = retired_snapshot {
                snapshot
                    .require_unchanged_locked(&inner)
                    .map_err(|refusal| refusal.into_api_error(&seed.work_ref))?;
            }
            if let Some(selection) = rejected_selection {
                selection.require_unchanged_locked(&inner, &seed.work_ref)?;
            }
        }
        let prompt = evaluation
            .as_ref()
            .filter(|s| s.reuse_identity.is_some())
            .map(|seed| {
                let key = if seed.mode == AcceptanceEvaluationMode::IndependentSession {
                    acceptance_evaluation_ordinal_key(&delegation_id, 1)
                } else {
                    delegation_id.clone()
                };
                acceptance_evaluation_attempt_prompt(prompt, &key, 1, None, seed)
            })
            .unwrap_or_else(|| prompt.to_owned());
        if prompt.len() > MAX_DELEGATION_PROMPT_BYTES {
            return Err(ApiError::bad_request(
                "host-authored evaluation brief is too large",
            ));
        }
        let now = stamp_now();
        let child_record = inner.create_session(
            agent,
            Some(title.clone()),
            cwd.clone(),
            child_project_id,
            model,
        );
        let child_session_id = child_record.session.id.clone();
        let child_index = inner
            .find_session_index(&child_session_id)
            .expect("just-created child session should be indexed");
        {
            let child_record = inner
                .session_mut_by_index(child_index)
                .expect("child session index should be valid");
            configure_delegation_child_prompt_settings(child_record, mode, &write_policy);
            child_record.session.parent_delegation_id = Some(delegation_id.clone());
        }
        let child_session =
            Self::wire_session_from_record(&self.server_instance_id, &inner.sessions[child_index]);
        let child_delta_session = Self::wire_session_summary_from_record(
            &self.server_instance_id,
            &inner.sessions[child_index],
        );
        // Identity is captured under the same lock that creates the actual
        // child and its delegation. It is not part of the request seed.
        let acceptance_evaluation = evaluation.map(|seed| {
            let identity = seed.reuse_identity.clone();
            let recovery = seed.evidence_recovery.clone();
            let ordinal_key =
                seed.mode == AcceptanceEvaluationMode::IndependentSession && identity.is_some();
            let mut target = seed.into_target(
                if ordinal_key {
                    acceptance_evaluation_ordinal_key(&delegation_id, 1)
                } else {
                    delegation_id.clone()
                },
                &parent_session_id,
            );
            target.attempt_history = identity.map(|identity| AcceptanceEvaluationAttemptHistory {
                schema_version: 1,
                parent_session_id: parent_session_id.clone(),
                child_session_id: child_session_id.clone(),
                cwd: cwd.clone(),
                identity,
                ordinal: 1,
                attempt_sequence: next_acceptance_attempt_sequence(&inner),
                evidence_recovery_enabled: recovery.is_some(),
                unfinished_evidence: None,
                requester_text_tainted: false,
                identity_refused: false,
                previous: Vec::new(),
                refusal: None,
                prepared_brief: None,
                citation_retry: None,
                refused_submissions: Vec::new(),
            });
            if let Some(manifest) = recovery {
                inner.acceptance_evidence_recovery.insert(
                    target.attempt_key.clone(),
                    Arc::new(Mutex::new(AcceptanceEvidenceRecovery::new(
                        manifest,
                        target.clone(),
                    ))),
                );
            }
            target
        });
        let record = DelegationRecord {
            original_project_id: parent_project_id.clone(),
            project_basis_recorded: true,
            id: delegation_id.clone(),
            parent_session_id,
            child_session_id: child_session_id.clone(),
            mode,
            status: DelegationStatus::Running,
            title,
            prompt,
            cwd,
            agent: child_session.agent,
            model: Some(child_session.model.clone()),
            write_policy,
            base_revision,
            created_at: now.clone(),
            started_at: Some(now),
            completed_at: None,
            result: None,
            submitted_review_result: None,
            post_submission_transport_error: None,
            review_result_recovery_probe_attempt: None,
            review_result_recovery_error: None,
            review_result_schema_version: None,
            queued_followup_prompt_id: None,
            review_result_submission_attempt: if mode == DelegationMode::Reviewer {
                1
            } else {
                0
            },
            acceptance_evaluation,
            attempt: DelegationAttemptState::default(),
        };
        let delegation_index = inner.delegations.len();
        inner.delegations.push(record.clone());
        inner.mark_delegation_mutated(delegation_index);
        inner.sync_running_read_only_delegation_index(delegation_index);
        let parent_card_delta = add_parent_delegation_card_locked(&mut inner, &record);
        // A failed save leaves the delegation in memory with unknown
        // durability. Name it, so a caller recovers it instead of spawning a
        // duplicate; its first turn is not started.
        let revision = self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!(
                "failed to persist delegation `{delegation_id}` (child session `{child_session_id}`); whether it survives is unknown and its first turn was not started. List delegations (termal_list_delegations) before spawning again: {err:#}"
            ))
        })?;
        if let Some(mut guard) = isolated_worktree_cleanup_guard.take() {
            guard.disarm();
        }
        self.publish_delta_locked(
            &inner,
            DeltaEvent::SessionCreated {
                revision,
                session_id: child_session.id.clone(),
                session: child_delta_session,
            },
        );
        if let Some(delta) = parent_card_delta {
            self.publish_parent_delegation_card_delta(&inner, revision, delta);
        }
        self.publish_delta_locked(
            &inner,
            DeltaEvent::DelegationCreated {
                revision,
                delegation: delegation_summary_from_record(&record),
            },
        );

        // Binding is external process I/O and must never run under the global
        // state mutex. It completes before the child's first synchronous turn
        // dispatch so that evaluate can use the persisted routing token.
        drop(inner);
        if let Some(target) = record
            .acceptance_evaluation
            .as_ref()
            .filter(|t| t.attempt_history.is_some())
        {
            if let Err(reason) = self.confirm_acceptance_evaluation_submission_durable(
                &AcceptanceEvaluationSubmitAuthority {
                    delegation_id: record.id.clone(),
                    target: target.clone(),
                },
                &record,
            ) {
                return Err(self.retire_unacknowledged_acceptance_evaluator(&record, &reason));
            }
        }

        #[cfg(test)]
        if record
            .prompt
            .contains(TEST_CANCEL_DELEGATION_BEFORE_START_PROMPT)
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_delegation_index(&record.id) {
                if let Some(delta) = mark_delegation_canceled_locked(
                    &mut inner,
                    index,
                    Some("test canceled delegation before child start".to_owned()),
                ) {
                    let revision = self.commit_locked(&mut inner).map_err(|err| {
                        ApiError::internal(format!(
                            "failed to persist test delegation cancelation: {err:#}"
                        ))
                    })?;
                    self.publish_delegation_lifecycle_delta(&inner, revision, delta);
                    drop(inner);
                }
            }
        }

        let runtime_prompt = build_delegation_prompt(&record);
        let delivery = match self.start_delegation_child_turn(
            &record.id,
            &record.child_session_id,
            runtime_prompt,
        ) {
            TurnDispatchDeliveryOutcome::Rejected(err) => {
                if err.status == StatusCode::CONFLICT
                    && err.message == DELEGATION_NO_LONGER_STARTABLE_MESSAGE
                {
                    return self.delegation_response_from_state(&record.id);
                }
                // The reason travels with the failure, so a refused start
                // says why rather than only that it failed.
                self.mark_delegation_failed_after_start_error(
                    &record.id,
                    &record.child_session_id,
                    &format!("child session failed to start: {}", err.message),
                )?;
                return self.delegation_response_from_state(&record.id);
            }
            delivery => delivery,
        };
        // The delegation is durable whatever happened to its first turn: a
        // held turn is reported with the delegation, never as an error that
        // would invite a duplicate spawn.
        self.delegation_response_after_turn(&record.id, delivery)
    }
}

/// Whether `agent` may run a delegation in `mode` under `write_policy`.
pub(crate) fn validate_delegation_agent_admission(
    agent: Agent,
    mode: DelegationMode,
    write_policy: &DelegationWritePolicy,
) -> Result<(), ApiError> {
    if mode == DelegationMode::Reviewer && !agent.supports_structured_review_results() {
        return Err(ApiError::bad_request(ACP_REVIEWER_DELEGATION_ERROR));
    }
    // Same reason as reviewer mode: the submission tool is admitted by
    // authenticated MCP tool identity, and evaluators stay Claude or Codex.
    if mode == DelegationMode::Evaluator && !agent.supports_acceptance_evaluations() {
        return Err(ApiError::bad_request(ACP_EVALUATOR_DELEGATION_ERROR));
    }
    if agent == Agent::OpenCode && *write_policy == DelegationWritePolicy::ReadOnly {
        return Err(ApiError::bad_request(OPENCODE_READ_ONLY_DELEGATION_ERROR));
    }
    // Kimi read-only children run in Kimi's Default (manual) mode and the host
    // answers every permission request they make (kimi_read_only.rs), so
    // `readOnly` is enforced for Kimi.
    Ok(())
}

pub(crate) fn validate_delegation_cwd_input(cwd: &str) -> Result<(), ApiError> {
    if cwd.chars().count() > MAX_DELEGATION_CWD_CHARS {
        return Err(ApiError::bad_request(format!(
            "delegation cwd must be at most {MAX_DELEGATION_CWD_CHARS} characters"
        )));
    }
    #[cfg(windows)]
    {
        let trimmed = cwd.trim();
        let path = FsPath::new(trimmed);
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
            match prefix.kind() {
                std::path::Prefix::Disk(_) if !path.is_absolute() => {
                    return Err(ApiError::bad_request(
                        "delegation cwd cannot be a drive-relative Windows path",
                    ));
                }
                std::path::Prefix::VerbatimDisk(_) if !path.is_absolute() => {
                    return Err(ApiError::bad_request(
                        "delegation cwd cannot be a drive-relative Windows path",
                    ));
                }
                std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _) => {
                    return Err(ApiError::bad_request("delegation cwd cannot be a UNC path"));
                }
                std::path::Prefix::DeviceNS(_) => {
                    return Err(ApiError::bad_request(
                        "delegation cwd cannot be a Windows device namespace path",
                    ));
                }
                std::path::Prefix::Verbatim(prefix) => {
                    let prefix = prefix.to_string_lossy();
                    if prefix.eq_ignore_ascii_case("GLOBALROOT")
                        || prefix.eq_ignore_ascii_case("Mup")
                    {
                        return Err(ApiError::bad_request(
                            "delegation cwd cannot be a Windows device namespace path",
                        ));
                    }
                }
                _ => {}
            }
        }
    }
    let _ = cwd;
    Ok(())
}

fn ensure_delegation_capacity(
    inner: &StateInner,
    parent_session_id: &str,
    mode: DelegationMode,
    write_policy: &DelegationWritePolicy,
) -> Result<(), ApiError> {
    let limit =
        if mode == DelegationMode::Reviewer && *write_policy == DelegationWritePolicy::ReadOnly {
            MAX_RUNNING_DELEGATIONS_FOR_READ_ONLY_REVIEWER
        } else {
            MAX_RUNNING_DELEGATIONS_PER_PARENT
        };
    let active = active_delegation_count_for_parent(inner, parent_session_id);
    if active >= limit {
        return Err(ApiError::conflict(format!(
            "parent session already has {active} active delegations; this request's limit is {limit}. \
             Wait for an existing delegation to become terminal or use fan-in, then retry with the same frozen input."
        )));
    }
    Ok(())
}

fn active_delegation_count_for_parent(inner: &StateInner, parent_session_id: &str) -> usize {
    inner
        .delegations
        .iter()
        .filter(|delegation| {
            delegation.parent_session_id == parent_session_id
                && !delegation_is_terminal(delegation.status)
        })
        .count()
}

fn delegation_depth_for_parent(inner: &StateInner, parent_session_id: &str) -> usize {
    let mut depth = 0;
    let mut current_session_id = parent_session_id;
    let mut seen = HashSet::new();
    while let Some(parent_delegation_id) = inner
        .sessions
        .iter()
        .find(|record| record.session.id == current_session_id)
        .and_then(|record| record.session.parent_delegation_id.as_deref())
    {
        if !seen.insert(parent_delegation_id.to_owned()) {
            break;
        }
        let Some(parent_delegation) = inner
            .delegations
            .iter()
            .find(|delegation| delegation.id == parent_delegation_id)
        else {
            break;
        };
        depth += 1;
        current_session_id = &parent_delegation.parent_session_id;
    }
    depth
}
