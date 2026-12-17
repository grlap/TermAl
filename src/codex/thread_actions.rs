// codex thread actions — fork, archive, unarchive, compact, rollback.
//
// codex threads are codex cli's native unit of session history: each
// codex conversation is a thread identified by a stable id and codex
// owns the canonical transcript. termal mirrors it locally and exposes
// thread-level operations in the ui — "fork thread" branches a new
// local session off an existing thread (like a git branch on a
// conversation), "archive" / "unarchive" hide a thread without deleting
// it, "compact" asks codex to summarize old turns to free context, and
// "rollback" rewinds the thread n turns (conversation undo).
//
// all five actions fan out through `perform_codex_json_rpc_request`
// (see `src/state.rs`), which issues one json-rpc call over the shared
// codex app-server runtime (see `src/codex/spawn.rs` for the spawn path and
// `src/codex/rpc.rs` for the request/response helpers). remote-backed
// sessions short-circuit to an upstream termal before local dispatch.
//
// live idle thread guard. every action resolves its source through
// `resolve_codex_thread_action_context` (see `src/state.rs`), which
// rejects requests against sessions that are running a turn, awaiting
// approval, have queued prompts, or never started a thread — so a
// thread can't be mutated mid-turn with codex and the local transcript
// drifting apart.
//
// fork history-unavailable fallback. if codex returns a forked thread
// without a `turns` array, termal still creates the new local session
// but pushes a markdown note explaining the earlier transcript could
// not be backfilled and new prompts continue from this point.
//
// rollback contract. `numTurns` counts trailing turns to drop. codex
// truncates server-side and returns the updated thread; termal replaces
// the local message list with the returned history (or falls back to a
// note) and forces status back to `Idle`. the next prompt reattaches
// via `thread/resume` (see `src/turns.rs`).
//
// the methods below sit in their own `impl AppState { ... }` block —
// rust allows multiple impl blocks per type across the modules of a
// crate, which is how `AppState`'s methods are spread over files. tests
// pinning these behaviors live in `src/tests/codex_threads.rs`.

use crate::codex::delegation_release::{
    CODEX_CHILD_ARCHIVE_RPC_TIMEOUT, CODEX_CHILD_UNARCHIVE_RPC_TIMEOUT,
    CODEX_THREAD_RECONCILIATION_TIMEOUT, CodexDelegationRelease, CodexReleaseOutcome,
    CodexRestoreOwner,
};
use crate::codex::shared_profile::SharedCodexProfile;
use crate::messages::{
    CodexThreadHistory, codex_thread_history_from_json, codex_thread_messages_from_json,
    push_session_markdown_note_on_record, replace_session_messages_on_record,
};
use crate::prompt_queue::session_has_runnable_queued_prompt;
use crate::runtime::{CodexResponseError, codex_fast_service_tier};
use crate::session::{
    record_has_archived_codex_thread, set_record_codex_thread_state, set_record_external_session_id,
};
use crate::state::{
    AppState, codex_approval_policy_from_json_value, codex_reasoning_effort_from_json_value,
    codex_sandbox_mode_from_json_value, default_forked_codex_session_name,
    resolve_forked_codex_workdir,
};
use crate::turns::make_preview;
use crate::wire::{
    Agent, ApiError, CodexThreadState, CreateSessionResponse, DeltaEvent, SessionStatus,
    StateResponse,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

impl AppState {
    /// Branches a new local session off an existing codex thread.
    ///
    /// sends `thread/fork` to codex with the source `threadId`; codex
    /// returns the new thread's id plus (optionally) its replayed turn
    /// history, inherited model / approval policy / sandbox mode /
    /// reasoning effort, and working directory. termal mints a fresh
    /// local codex session, rebuilds typed messages from the returned
    /// turns via `codex_thread_messages_from_json`, and persists a
    /// `SessionCreated` delta.
    ///
    /// if codex omits the turn history, the forked session is created
    /// anyway and a markdown note is pushed onto it explaining that the
    /// earlier transcript could not be replayed and that new prompts
    /// continue on the forked thread from this point.
    ///
    /// the live-idle-thread guard rejects forks from a session that is
    /// mid-turn, awaiting approval, has queued prompts, or has never
    /// started a thread — all cases where the source thread id or
    /// transcript would be inconsistent with the fork result.
    pub(crate) fn fork_codex_thread(
        &self,
        session_id: &str,
    ) -> std::result::Result<CreateSessionResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_fork_codex_thread(session_id);
        }

        let context = self.resolve_codex_thread_action_context(session_id)?;
        // The launch admission, held across the generation read and the fork,
        // keeps any account action from changing the account in between, so
        // the fork records the generation of the account that created it.
        let _fork_admission = self
            .codex_account
            .admit_launch()
            .map_err(|error| ApiError::conflict(error.to_string()))?;
        let fork_generation = self.codex_account.account_generation();
        let fork_result = self.perform_codex_json_rpc_request_for(
            context.shared_codex_profile,
            "thread/fork",
            json!({
                "threadId": context.thread_id,
            }),
            Duration::from_secs(30),
        )?;

        let fork_thread_id = fork_result
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::internal("Codex thread fork did not return a thread id"))?
            .to_owned();
        // The app-server keeps the fork in memory with none of TermAl's
        // thread configuration, so its first resume has to reload it
        // (thread_reload.rs).
        if let Some(runtime) = self.running_shared_codex_runtime(context.shared_codex_profile) {
            runtime
                .sessions
                .note_thread_config(&fork_thread_id, Value::Null);
        }
        let fork_name = default_forked_codex_session_name(
            &context.name,
            fork_result.pointer("/thread/name").and_then(Value::as_str),
        );
        let fork_model = fork_result
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&context.model)
            .to_owned();
        let fork_workdir = resolve_forked_codex_workdir(
            fork_result.get("cwd").and_then(Value::as_str),
            &context.workdir,
            context.project_id.as_deref(),
            self,
        )?;
        let approval_policy = fork_result
            .get("approvalPolicy")
            .and_then(codex_approval_policy_from_json_value)
            .unwrap_or(context.approval_policy);
        let sandbox_mode = fork_result
            .get("sandbox")
            .and_then(codex_sandbox_mode_from_json_value)
            .unwrap_or(context.sandbox_mode);
        let reasoning_effort = fork_result
            .get("reasoningEffort")
            .and_then(codex_reasoning_effort_from_json_value)
            .unwrap_or(context.reasoning_effort);
        let reported_service_tier = fork_result
            .get("serviceTier")
            .or_else(|| fork_result.pointer("/thread/serviceTier"))
            .and_then(Value::as_str);
        let fast_mode =
            codex_fast_service_tier(&fork_model, &context.model_options).is_some_and(|fast_tier| {
                reported_service_tier
                    .map(|tier| tier.eq_ignore_ascii_case(&fast_tier.id))
                    .unwrap_or(context.fast_mode)
            });
        let fork_preview = fork_result
            .pointer("/thread/preview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(make_preview);
        let fork_thread = fork_result
            .get("thread")
            .ok_or_else(|| ApiError::internal("Codex thread fork did not return a thread"))?;

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let fork_messages = codex_thread_messages_from_json(&mut inner, fork_thread);
        let mut record = inner.create_session(
            Agent::Codex,
            Some(fork_name),
            fork_workdir,
            context.project_id.clone(),
            Some(fork_model),
        );
        record.session.model_options = context.model_options.clone();
        record.session.codex_fast_mode = fast_mode;
        record.codex_approval_policy = approval_policy;
        record.session.approval_policy = Some(approval_policy);
        record.codex_sandbox_mode = sandbox_mode;
        record.session.sandbox_mode = Some(sandbox_mode);
        // The fork lives beside its source thread, in that app-server's home.
        record.codex_thread_profile = Some(context.shared_codex_profile);
        record.codex_reasoning_effort = reasoning_effort;
        record.session.reasoning_effort = Some(reasoning_effort);
        set_record_external_session_id(&mut record, Some(fork_thread_id.clone()));
        record.codex_thread_account_generation = Some(fork_generation);
        if let Some(fork_messages) = fork_messages {
            replace_session_messages_on_record(&mut record, fork_messages, fork_preview);
        } else {
            let note_message_id = inner.next_message_id();
            push_session_markdown_note_on_record(
                &mut record,
                note_message_id,
                "Forked Codex thread",
                format!(
                    "Forked from `{}` into live Codex thread `{}`.\n\nPreview: {}\n\nCodex did not return the earlier thread history for this fork, so TermAl could not backfill the transcript. New prompts here continue on the forked thread from this point forward.",
                    context.name,
                    fork_thread_id,
                    fork_preview
                        .as_deref()
                        .unwrap_or("No thread preview was returned.")
                ),
            );
        }

        let index = inner
            .find_session_index(&record.session.id)
            .expect("just-created Codex session must be present in the index");
        inner.sessions[index] = record.clone();
        // See `create_session`: re-stamp the record after the
        // whole-struct replace so the persist thread picks up the
        // rewrite instead of skipping it at the delta watermark.
        let _ = inner.session_mut_by_index(index);
        let revision = self
            .commit_session_created_locked(&mut inner, &record)
            .map_err(|err| {
                ApiError::internal(format!("failed to persist forked Codex session: {err:#}"))
            })?;
        let created_record = inner
            .find_session_index(&record.session.id)
            .and_then(|index| inner.sessions.get(index))
            .expect("just-created Codex session must be present in the index");
        let session = AppState::wire_session_from_record(&self.server_instance_id, created_record);
        let delta_session =
            AppState::wire_session_summary_from_record(&self.server_instance_id, created_record);
        self.publish_delta_locked(
            &inner,
            DeltaEvent::SessionCreated {
                revision,
                session_id: session.id.clone(),
                session: delta_session,
            },
        );
        drop(inner);

        Ok(CreateSessionResponse {
            session_id: session.id.clone(),
            session,
            revision,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    /// Hides a codex thread from the ui without killing its history.
    ///
    /// sends `thread/archive` to codex for the session's thread id and,
    /// on success, flips the local `codex_thread_state` to `Archived`
    /// and pushes a markdown note telling the user to unarchive before
    /// sending more prompts. the codex-side thread is preserved; only
    /// the termal-side visibility and dispatch eligibility change.
    ///
    /// the live-idle-thread guard rejects archiving while a turn is in
    /// flight — archiving mid-turn would let a turn complete against a
    /// thread the ui has already hidden. an already-archived thread
    /// is an idempotent success. A failed RPC requires positive reconciliation.
    pub(crate) fn archive_codex_thread(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_archive_codex_thread(session_id);
        }

        let previous_outcome = self.wait_for_codex_child_release(session_id)?;

        let context = self.resolve_codex_thread_action_context(session_id)?;
        // A retry must not put a second archive behind an uncompleted first
        // one. A definitive rejection of the retry would say nothing about
        // that first request. Reconcile it read-only before issuing any RPC.
        if matches!(previous_outcome, Some(CodexReleaseOutcome::Ambiguous(_)))
            && context.thread_state != Some(CodexThreadState::Archived)
        {
            let confirmed_archived = self.probe_codex_archive_state(
                context.shared_codex_profile,
                &context.thread_id,
                true,
            );
            if !confirmed_archived {
                let previous = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    inner
                        .find_session_index(session_id)
                        .and_then(|index| inner.sessions[index].codex_delegation_release.clone())
                };
                if !previous
                    .as_ref()
                    .is_some_and(|release| release.archive_origin_has_exited(self))
                    || !self.probe_codex_archive_state(
                        context.shared_codex_profile,
                        &context.thread_id,
                        false,
                    )
                {
                    return Err(ApiError::conflict(
                        "previous Codex archive is still unconfirmed; retry after it completes or the old runtime exits",
                    ));
                }
                // The old process is dead and a replacement confirms Active;
                // a new manual archive cannot race the previous operation.
            } else {
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                let index = inner
                    .find_session_index(session_id)
                    .ok_or_else(|| ApiError::not_found("session not found"))?;
                if inner.sessions[index].external_session_id.as_deref() != Some(&context.thread_id)
                {
                    return Err(ApiError::conflict(
                        "Codex thread changed during archive reconciliation",
                    ));
                }
                set_record_codex_thread_state(
                    inner
                        .session_mut_by_index(index)
                        .expect("validated session index"),
                    CodexThreadState::Archived,
                );
                self.commit_locked(&mut inner).map_err(|error| {
                    ApiError::internal(format!("failed persisting confirmed archive: {error:#}"))
                })?;
                if let Some(release) = &inner.sessions[index].codex_delegation_release {
                    release.confirm_completed_outcome(CodexReleaseOutcome::Archived);
                }
                let snapshot = self.immutable_state_snapshot_locked(&inner);
                drop(inner);
                return Ok(snapshot.materialize());
            }
        }
        if context.thread_state == Some(CodexThreadState::Archived) {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if let Some(index) = inner.find_session_index(session_id) {
                let record = &inner.sessions[index];
                if record.external_session_id.as_deref() == Some(&context.thread_id)
                    && record_has_archived_codex_thread(record)
                {
                    if let Some(release) = &record.codex_delegation_release {
                        release.confirm_completed_outcome(CodexReleaseOutcome::Archived);
                    }
                }
            }
            drop(inner);
            return Ok(self.summary_snapshot());
        }
        let barrier = Arc::new(CodexDelegationRelease::default());
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &mut inner.sessions[index];
            if record.external_session_id.as_deref() != Some(&context.thread_id)
                || record.runtime_stop_in_progress
                || session_has_runnable_queued_prompt(record)
                || matches!(
                    record.session.status,
                    SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                )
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
            {
                return Err(ApiError::conflict(
                    "Codex thread changed before archive admission; retry",
                ));
            }
            if let Some(previous) = &record.codex_delegation_release {
                *barrier
                    .undurable_terminal
                    .lock()
                    .expect("Codex release durability mutex poisoned") = previous
                    .undurable_terminal
                    .lock()
                    .expect("Codex release durability mutex poisoned")
                    .clone();
            }
            record.codex_delegation_release = Some(barrier.clone());
        }
        let mut archive_attempted = false;
        let mut rejected = false;
        let mut confirmed_not_archived = false;
        let outcome = (|| {
            // Preserve and confirm any terminal-result obligation before archive.
            barrier.retry_durability(self)?;
            let runtime = self
                .shared_codex_runtime_for(context.shared_codex_profile)
                .map_err(|error| {
                    ApiError::internal(format!("failed to start Codex runtime: {error:#}"))
                })?;
            barrier.record_archive_origin(&runtime, context.shared_codex_profile);
            archive_attempted = true;
            if let Err(error) = self.perform_codex_json_rpc_request_on_runtime(
                &runtime,
                "thread/archive",
                json!({
                    "threadId": context.thread_id,
                }),
                CODEX_CHILD_ARCHIVE_RPC_TIMEOUT,
            ) {
                rejected = matches!(error, CodexResponseError::JsonRpc(_));
                eprintln!("codex archive> thread={} error={error}", context.thread_id);
                if !self.probe_codex_archive_state(
                    context.shared_codex_profile,
                    &context.thread_id,
                    true,
                ) {
                    confirmed_not_archived = rejected
                        && self.probe_codex_archive_state(
                            context.shared_codex_profile,
                            &context.thread_id,
                            false,
                        );
                    return Err(error.into_api_error("thread/archive"));
                }
            }

            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            if inner.sessions[index].external_session_id.as_deref() != Some(&context.thread_id) {
                return Err(ApiError::conflict("Codex thread changed during archive"));
            }
            let note_message_id = inner.next_message_id();
            set_record_codex_thread_state(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                CodexThreadState::Archived,
            );
            push_session_markdown_note_on_record(
                inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid"),
                note_message_id,
                "Archived Codex thread",
                format!(
                    "Archived the live Codex thread `{}`.\n\nUse **Unarchive** to restore it later before sending more prompts.",
                    context.thread_id
                ),
            );
            self.commit_locked(&mut inner).map_err(|err| {
                ApiError::internal(format!(
                    "failed to persist archived Codex thread note: {err:#}"
                ))
            })?;
            Ok(self.immutable_state_snapshot_locked(&inner))
        })();
        barrier.finish(match &outcome {
            Ok(_) => CodexReleaseOutcome::Archived,
            Err(_) if confirmed_not_archived => CodexReleaseOutcome::NotArchived,
            Err(error) if rejected => CodexReleaseOutcome::Rejected(error.message.clone()),
            Err(error) if !archive_attempted => CodexReleaseOutcome::NotSent(error.message.clone()),
            Err(error) => CodexReleaseOutcome::Ambiguous(error.message.clone()),
        });
        outcome.map(|snapshot| snapshot.materialize())
    }

    /// Positive identity in archived inventory is evidence; absence, a page
    /// budget or probe errors leave the archive failure unresolved. This query
    /// runs only after a failed archive, never as a startup sweep.
    fn confirm_codex_thread_archived(
        &self,
        profile: SharedCodexProfile,
        thread_id: &str,
    ) -> Result<bool, ApiError> {
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if inner.sessions.iter().any(|record| {
                record.external_session_id.as_deref() == Some(thread_id)
                    && record.session.codex_thread_state == Some(CodexThreadState::Archived)
            }) {
                return Ok(true); // A matching late notification is positive evidence too.
            }
        }
        self.confirm_codex_thread_in_inventory(profile, thread_id, true)
    }

    // Absence is normal; probe failure is operational evidence and gets its
    // own diagnostic on every automatic/manual/retry reconciliation path.
    pub(crate) fn probe_codex_archive_state(
        &self,
        profile: SharedCodexProfile,
        thread_id: &str,
        archived: bool,
    ) -> bool {
        let result = if archived {
            self.confirm_codex_thread_archived(profile, thread_id)
        } else {
            self.confirm_codex_thread_in_inventory(profile, thread_id, false)
        };
        result.unwrap_or_else(|error| {
            eprintln!("codex archive reconciliation> thread={thread_id} archived={archived} probe_error={}", error.message);
            false
        })
    }

    // Local Active may be stale. Only a matching inventory entry confirms
    // non-archive; missing/partial pages never establish the opposite state.
    pub(crate) fn confirm_codex_thread_in_inventory(
        &self,
        profile: SharedCodexProfile,
        thread_id: &str,
        archived: bool,
    ) -> Result<bool, ApiError> {
        let deadline = std::time::Instant::now() + CODEX_THREAD_RECONCILIATION_TIMEOUT;
        let mut cursor = Value::Null;
        let mut seen = HashSet::new();
        for _ in 0..20 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let page = self.perform_codex_json_rpc_request_for(profile, "thread/list", json!({
                "archived": archived, "limit": 100, "cursor": cursor, "modelProviders": [],
                "sourceKinds": ["cli", "vscode", "exec", "appServer", "subAgent",
                    "subAgentReview", "subAgentCompact", "subAgentThreadSpawn", "subAgentOther", "unknown"]
            }), remaining)?;
            let data = page
                .get("data")
                .and_then(Value::as_array)
                .ok_or_else(|| ApiError::internal("invalid Codex thread inventory"))?;
            if data
                .iter()
                .any(|thread| thread.get("id").and_then(Value::as_str) == Some(thread_id))
            {
                return Ok(true);
            }
            let Some(next) = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Ok(false);
            };
            if !seen.insert(next.to_owned()) {
                return Ok(false);
            }
            cursor = Value::String(next.to_owned());
        }
        Ok(false)
    }

    /// Restores a previously archived codex thread.
    ///
    /// sends `thread/unarchive` to codex, flips the local
    /// `codex_thread_state` back to `Active`, and pushes a markdown
    /// note confirming the restoration so the session can resume taking
    /// prompts. a session whose thread is not currently archived returns
    /// a 409 conflict rather than issuing the request.
    ///
    /// the live-idle-thread guard still applies — the source session
    /// must be idle with no queued prompts so the state transition
    /// cannot race a concurrent turn or dispatch.
    pub(crate) fn unarchive_codex_thread(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        self.unarchive_codex_thread_with_owner(session_id, CodexRestoreOwner::Manual)
    }

    pub(crate) fn unarchive_codex_thread_with_owner(
        &self,
        session_id: &str,
        owner: CodexRestoreOwner,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_unarchive_codex_thread(session_id);
        }

        self.wait_for_codex_child_release(session_id)?;

        let context = self.resolve_codex_thread_action_context(session_id)?;
        if context.thread_state != Some(CodexThreadState::Archived) {
            return Err(ApiError::conflict(
                "the current Codex thread is not archived",
            ));
        }
        self.perform_codex_json_rpc_request_for(
            context.shared_codex_profile,
            "thread/unarchive",
            json!({
                "threadId": context.thread_id,
            }),
            CODEX_CHILD_UNARCHIVE_RPC_TIMEOUT,
        )?;

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let note_message_id = inner.next_message_id();
        set_record_codex_thread_state(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            CodexThreadState::Active,
        );
        push_session_markdown_note_on_record(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            note_message_id,
            "Restored Codex thread",
            format!(
                "Restored the archived Codex thread `{}` so the session can continue using it.",
                context.thread_id
            ),
        );
        // The external restore already succeeded. Keep compensation ownership
        // even if the following local persistence operation fails.
        if let Some(release) = &inner.sessions[index].codex_delegation_release {
            release.followup_restore_owned.store(
                owner == CodexRestoreOwner::Followup,
                std::sync::atomic::Ordering::Release,
            );
            release.confirm_completed_outcome(CodexReleaseOutcome::Restored);
        }
        self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!(
                "failed to persist restored Codex thread note: {err:#}"
            ))
        })?;
        let snapshot = self.immutable_state_snapshot_locked(&inner);
        drop(inner);
        Ok(snapshot.materialize())
    }

    /// Asks codex to summarize older turns to free context window.
    ///
    /// sends `thread/compact/start` to codex; the server-side thread
    /// transitions to a compacted representation that relies on a
    /// summary for its older turns. the local termal transcript is left
    /// untouched (so the user still sees the full history in the ui)
    /// and a markdown note is appended explaining that the live codex
    /// thread now relies on a compacted summary internally.
    ///
    /// the live-idle-thread guard prevents compacting while a turn is
    /// in flight — compacting mid-turn would change the context the
    /// turn is running against.
    pub(crate) fn compact_codex_thread(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_compact_codex_thread(session_id);
        }

        let context = self.resolve_codex_thread_action_context(session_id)?;
        self.perform_codex_json_rpc_request_for(
            context.shared_codex_profile,
            "thread/compact/start",
            json!({
                "threadId": context.thread_id,
            }),
            Duration::from_secs(30),
        )?;

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let note_message_id = inner.next_message_id();
        {
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            record.engram.mark_context_refresh_needed(None);
            record.mark_session_role_compaction_refresh();
        }
        push_session_markdown_note_on_record(
            inner
                .session_mut_by_index(index)
                .expect("session index should be valid"),
            note_message_id,
            "Started Codex compaction",
            format!(
                "Started Codex context compaction for live thread `{}`.\n\nThe TermAl transcript stays intact, but the live Codex thread may now rely on a compacted summary internally.",
                context.thread_id
            ),
        );
        self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!("failed to persist Codex compaction note: {err:#}"))
        })?;
        let snapshot = self.immutable_state_snapshot_locked(&inner);
        drop(inner);
        Ok(snapshot.materialize())
    }

    /// Rewinds the codex thread by `num_turns` turns (conversation undo).
    ///
    /// `num_turns` counts how many trailing turns to drop; zero is
    /// rejected as a bad request. sends `thread/rollback` with the
    /// thread id and turn count; codex truncates the server-side thread
    /// and returns the updated `thread` payload with `turns` populated.
    /// termal rebuilds the local message list from the returned turns and
    /// replaces the session's transcript (clearing it when `turns` is an
    /// explicit empty array confirming zero remaining turns and the local
    /// session has not changed since rollback admission), then forces the
    /// session status back to `Idle` so the user can submit the next
    /// prompt (which reattaches to the shortened thread via `thread/resume`;
    /// see `src/turns.rs`).
    ///
    /// if `turns` is an explicit empty array but the local session
    /// changed while `thread/rollback` was in flight (new turn generation,
    /// thread change, active/stopping/approval status, or runnable queued
    /// prompt), termal leaves the newer local record untouched and returns
    /// a 409 conflict instructing the caller to refresh before another
    /// operation.
    ///
    /// if codex omits `turns` or returns unprojectable turn history, the
    /// local transcript is left in place with its timestamps intact and a
    /// markdown note is appended warning that the local transcript may no
    /// longer exactly match the live codex thread.
    ///
    /// the live-idle-thread guard rejects rollbacks at admission time when a
    /// session is running, awaiting approval, or has queued prompts.
    pub(crate) fn rollback_codex_thread(
        &self,
        session_id: &str,
        num_turns: usize,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_rollback_codex_thread(session_id, num_turns);
        }
        if num_turns == 0 {
            return Err(ApiError::bad_request("rollback requires at least one turn"));
        }

        let context = self.resolve_codex_thread_action_context(session_id)?;
        let rollback_result = self.perform_codex_json_rpc_request_for(
            context.shared_codex_profile,
            "thread/rollback",
            json!({
                "threadId": context.thread_id,
                "numTurns": num_turns,
            }),
            Duration::from_secs(30),
        )?;
        let rollback_thread = rollback_result
            .get("thread")
            .ok_or_else(|| ApiError::internal("Codex thread rollback did not return a thread"))?;
        let rollback_preview = rollback_thread
            .get("preview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(make_preview);

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let rollback_history = codex_thread_history_from_json(&mut inner, rollback_thread);
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        match rollback_history {
            CodexThreadHistory::Messages(rollback_messages) => {
                replace_session_messages_on_record(
                    inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid"),
                    rollback_messages,
                    rollback_preview,
                );
            }
            CodexThreadHistory::Empty => {
                let record = &inner.sessions[index];
                if record.external_session_id.as_deref() != Some(&context.thread_id)
                    || record.active_turn_generation != context.active_turn_generation
                    || record.runtime_stop_in_progress
                    || matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
                    || session_has_runnable_queued_prompt(record)
                {
                    return Err(ApiError::conflict(
                        "Codex thread rollback returned an empty history, but the local session changed while rollback was in flight; refresh the session before another operation",
                    ));
                }
                replace_session_messages_on_record(
                    inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid"),
                    Vec::new(),
                    None,
                );
            }
            CodexThreadHistory::Unavailable => {
                let turn_label = if num_turns == 1 { "turn" } else { "turns" };
                let note_message_id = inner.next_message_id();
                push_session_markdown_note_on_record(
                    inner
                        .session_mut_by_index(index)
                        .expect("session index should be valid"),
                    note_message_id,
                    "Rolled back Codex thread",
                    format!(
                        "Rolled back the live Codex thread `{}` by {} {}.\n\nCodex did not return the updated thread history for this rollback, so TermAl kept the earlier local transcript above. It may not exactly match the live Codex thread after this point.",
                        context.thread_id, num_turns, turn_label
                    ),
                );
            }
        }
        inner
            .session_mut_by_index(index)
            .expect("session index should be valid")
            .session
            .status = SessionStatus::Idle;
        self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!("failed to persist Codex rollback state: {err:#}"))
        })?;
        let snapshot = self.immutable_state_snapshot_locked(&inner);
        drop(inner);
        Ok(snapshot.materialize())
    }
}
