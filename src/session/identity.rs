// Session-level identity plumbing: message IDs, agent-side "external"
// session IDs (Claude's `session_id`, Codex's `threadId`, ACP's
// conversation id), and the Codex-specific thread state that sits
// alongside them. Every method here that mutates a session is either
// a one-shot setter or the runtime-token-guarded `_if_runtime_matches`
// variant (see `turn_lifecycle.rs` for the RuntimeToken staleness
// pattern — a stray event from a torn-down runtime must not clobber
// state owned by the new runtime).
//
// Why "external" vs "TermAl" id. Every session has two identities:
// the stable TermAl-side `session.id` (generated on create, persisted
// in `~/.termal/*.json`, used by all SSE traffic) and an agent-
// assigned `external_session_id` that the agent reuses across
// `thread/resume` + `ClaudeSessionHandle::resume` to stay on the same
// conversation thread across subprocess restarts. The agent never
// sees TermAl ids; TermAl never shows external ids to users. This
// file is where the two are bound/unbound as threads start, resume,
// and finish.
//
// Codex thread state. When the shared Codex runtime (see
// `codex/shared_mgr.rs`) pushes a `thread/started` or `thread/resumed`
// notification, `set_codex_thread_state_if_runtime_matches` stamps
// the per-session `codex_thread_state` so the UI's thread indicator
// updates in sync with the external id.

use crate::acp::{GeminiConfigRefreshDeferred, GeminiPromptDeferred, GeminiRefreshBudget};
use crate::gemini::{GeminiConversationState, GeminiResetConfirmation, gemini_refresh_matches};
use crate::persist::open_sqlite_state_read_connection;
use crate::persist::{PersistFence, PersistFenceTarget};
use crate::session::interaction::{normalized_codex_thread_state, set_record_external_session_id};
use crate::session::runtime::RuntimeToken;
use crate::state::sse_broadcast::PersistDispatch;
use crate::state::{AppState, PersistRequest, RuntimeMatchOutcome, SessionRecord};
use crate::wire::CodexThreadState;
use anyhow::{Result, anyhow, bail};
use std::time::Duration;
use uuid::Uuid;

/// A Codex session's newly saved thread records the account generation it was
/// saved under; a resumed thread, saved again with the same id, keeps its own.
fn stamp_new_codex_thread_generation(
    record: &mut SessionRecord,
    previous_thread: Option<String>,
    generation: u64,
) {
    if record.session.agent.supports_codex_prompt_settings()
        && record.external_session_id.is_some()
        && record.external_session_id != previous_thread
    {
        record.codex_thread_account_generation = Some(generation);
    }
}

impl AppState {
    pub(crate) fn gemini_conversation(
        &self,
        session_id: &str,
        external_id: &str,
    ) -> Option<GeminiConversationState> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let record = &inner.sessions[inner.find_session_index(session_id)?];
        record.gemini_conversation_for(external_id).cloned()
    }

    // A replacement may bind the conversation while its predecessor is saving a
    // speculative model change. Do not use that bit until the writer settles it.
    pub(crate) fn settled_gemini_conversation(
        &self,
        session_id: &str,
        external_id: &str,
    ) -> Result<Option<GeminiConversationState>> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(record) = inner
            .find_session_index(session_id)
            .map(|i| &inner.sessions[i])
        else {
            return Ok(None);
        };
        if record.external_session_id.as_deref() != Some(external_id) {
            return Ok(None);
        }
        if record.gemini_override_reservation.is_some() {
            return Err(GeminiPromptDeferred::ConfigChanged.into());
        }
        Ok(record.gemini_conversation_for(external_id).cloned())
    }

    pub(crate) fn save_gemini_conversation(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        external_id: &str,
        model_override_applied: bool,
        promotion_guidance: Option<bool>,
        reservation: Option<Uuid>,
        timeout: Duration,
    ) -> Result<Option<GeminiConversationState>> {
        let clock = self.engram_budget_clock();
        let fence_deadline = clock.now() + timeout;
        let (expected, dispatch, captured_generation) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or(GeminiPromptDeferred::ConfigChanged)?;
            let record = &mut inner.sessions[index];
            if !record.runtime.matches_runtime_token(token) || record.runtime_stop_in_progress {
                return Err(GeminiPromptDeferred::ConfigChanged.into());
            }
            let binding = record.external_session_id.as_deref();
            let newly_bound = binding.is_none() && promotion_guidance.is_some();
            if binding != Some(external_id) && !newly_bound {
                return Ok(None);
            }
            // A reader can revoke the saved reset after the writer snapshots
            // the model. Only the reset or reservation owner may clear that bit.
            if record.gemini_override_reservation.is_some()
                || ((!model_override_applied || reservation.is_some())
                    && record
                        .gemini_conversation_for(external_id)
                        .is_some_and(|row| row.model_override_applied))
            {
                return Err(GeminiPromptDeferred::ConfigChanged.into());
            }
            record.gemini_override_reservation = reservation;
            let previous = record.gemini_conversation_for(external_id);
            let expected = GeminiConversationState {
                external_id: external_id.to_owned(),
                model_override_applied,
                confirmed_reset: if newly_bound {
                    None
                } else {
                    previous.and_then(|row| row.confirmed_reset.clone())
                },
                guidance_owed: if newly_bound {
                    promotion_guidance.unwrap_or_default()
                } else {
                    previous.is_some_and(|previous| previous.guidance_owed)
                },
            };
            if previous == Some(&expected)
                && reservation.is_none()
                && record.gemini_conversation_is_durable(external_id, &expected)
            {
                return Ok(Some(expected));
            }
            let (dispatch, captured_generation) = if previous == Some(&expected) {
                (None, record.gemini_conversation_generation)
            } else {
                if newly_bound {
                    set_record_external_session_id(record, Some(external_id.to_owned()));
                }
                record.gemini_conversation = Some(expected.clone());
                record.mark_gemini_conversation_dirty();
                let generation = record.gemini_conversation_generation;
                inner.stamp_session_at_index(index);
                let outcome = if newly_bound {
                    self.commit_gemini_snapshot_locked(&mut inner)?
                } else {
                    self.persist_internal_locked_with_outcome(&inner)?
                };
                outcome.require_session_saved(session_id)?;
                (Some(outcome.dispatch), generation)
            };
            (expected, dispatch, captured_generation)
        };
        let target = PersistFenceTarget::GeminiConversation {
            session_id: session_id.to_owned(),
            expected: expected.clone(),
        };
        if dispatch != Some(PersistDispatch::Synchronous) {
            let (fence, waiter) =
                PersistFence::new_with_clock(target.clone(), fence_deadline, clock);
            if self
                .persist_tx
                .send(PersistRequest::Fence(Box::new(fence)))
                .is_ok()
            {
                waiter.wait().map_err(|error| {
                    anyhow!("Gemini conversation row was not acknowledged: {error:?}")
                })?;
                self.record_durable_gemini_conversation(
                    session_id,
                    captured_generation,
                    external_id,
                    &expected,
                );
                return Ok(Some(expected));
            }
            if dispatch == Some(PersistDispatch::BackgroundQueued) {
                bail!("Gemini conversation persistence worker is unavailable");
            }
        }
        let connection = open_sqlite_state_read_connection(&self.persistence_path)?;
        if !target.is_already_durable(&connection)? {
            bail!("Gemini conversation was not confirmed in its saved row");
        }
        self.record_durable_gemini_conversation(
            session_id,
            captured_generation,
            external_id,
            &expected,
        );
        Ok(Some(expected))
    }

    fn record_durable_gemini_conversation(
        &self,
        session_id: &str,
        generation: u64,
        external_id: &str,
        expected: &GeminiConversationState,
    ) {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return;
        };
        inner.sessions[index].record_durable_gemini_conversation(
            generation,
            Some(external_id.to_owned()),
            Some(expected.clone()),
        );
    }

    // Called with the ACP reader's cache locked after fencing the protected row.
    // Commit the clear only while the same runtime owns that acknowledged row.
    pub(crate) fn save_confirmed_gemini_reset(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        expected: &GeminiConversationState,
        confirmation: GeminiResetConfirmation,
        refresh: Option<(&GeminiRefreshBudget, &str)>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or(GeminiPromptDeferred::ConfigChanged)?;
        let record = &mut inner.sessions[index];
        if !record.runtime.matches_runtime_token(token)
            || record.runtime_stop_in_progress
            || record.gemini_override_reservation.is_some()
            || record.gemini_conversation_for(&expected.external_id) != Some(expected)
        {
            return Err(GeminiPromptDeferred::ConfigChanged.into());
        }
        if let Some((budget, model)) = refresh {
            if !gemini_refresh_matches(record, token, model) {
                return Err(GeminiConfigRefreshDeferred.into());
            }
            budget.remaining()?;
        }
        let conversation = record
            .gemini_conversation
            .as_mut()
            .expect("matched Gemini conversation");
        if !conversation.model_override_applied
            && conversation.confirmed_reset.as_ref() == Some(&confirmation)
        {
            return Ok(());
        }
        conversation.confirmed_reset = Some(confirmation);
        conversation.model_override_applied = false;
        record.mark_gemini_conversation_dirty();
        inner.stamp_session_at_index(index);
        if let Err(error) = self.persist_session_internal_locked(&inner, session_id) {
            inner.sessions[index].gemini_conversation = Some(expected.clone());
            inner.sessions[index].mark_gemini_conversation_dirty();
            inner.stamp_session_at_index(index);
            return Err(error.context(GeminiPromptDeferred::ConversationNotDurable));
        }
        Ok(())
    }

    // Queue the correction behind any in-flight row write, even if its fence
    // expired. The next prompt still fences the exact owning row before use.
    pub(crate) fn settle_gemini_override_reservation(
        &self,
        session_id: &str,
        reservation: Uuid,
        external_id: &str,
        undo: bool,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(());
        };
        let record = &mut inner.sessions[index];
        if record.gemini_override_reservation != Some(reservation) {
            return Ok(());
        }
        record.gemini_override_reservation = None;
        if !undo || record.gemini_conversation_for(external_id).is_none() {
            return Ok(());
        }
        if let Some(conversation) = &mut record.gemini_conversation {
            conversation.model_override_applied = false;
            record.mark_gemini_conversation_dirty();
        }
        inner.stamp_session_at_index(index);
        self.persist_session_internal_locked(&inner, session_id)
    }

    // Reserve the first guidance frame only after the owning row is durable.
    // Stop before admission leaves the obligation attached to the external ID.
    pub(crate) fn admit_gemini_prompt(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        external_id: &str,
        expected: Option<&GeminiConversationState>,
        includes_guidance: bool,
        confirmed_reset: Option<&GeminiResetConfirmation>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Err(GeminiPromptDeferred::ConfigChanged.into());
        };
        let record = &mut inner.sessions[index];
        if !record.runtime.matches_runtime_token(token)
            || record.runtime_stop_in_progress
            || record.external_session_id.as_deref() != Some(external_id)
            || record.gemini_override_reservation.is_some()
            || record.gemini_conversation_for(external_id) != expected
        {
            return Err(GeminiPromptDeferred::ConfigChanged.into());
        }
        if includes_guidance || confirmed_reset.is_some() {
            let Some(conversation) = record
                .gemini_conversation
                .as_mut()
                .filter(|c| !includes_guidance || c.guidance_owed)
            else {
                return Err(GeminiPromptDeferred::ConfigChanged.into());
            };
            if includes_guidance {
                conversation.guidance_owed = false;
            }
            if let Some(proof) = confirmed_reset {
                conversation.model_override_applied = false;
                conversation.confirmed_reset = Some(proof.clone());
            }
            record.mark_gemini_conversation_dirty();
            inner.stamp_session_at_index(index);
            if let Err(error) = self.persist_session_internal_locked(&inner, session_id) {
                inner.sessions[index].gemini_conversation = expected.cloned();
                inner.sessions[index].mark_gemini_conversation_dirty();
                inner.stamp_session_at_index(index);
                return Err(error.context(GeminiPromptDeferred::ConversationNotDurable));
            }
        }
        Ok(())
    }

    /// Whether a saved Codex thread whose history is lost may be replaced by
    /// a fresh thread: only when it was saved under the current account
    /// generation. After an account action a lost thread is never silently
    /// replaced.
    pub(crate) fn lost_codex_thread_may_restart(&self, session_id: &str, thread_id: &str) -> bool {
        let generation = self.codex_account.account_generation();
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .map(|index| &inner.sessions[index])
            .is_some_and(|record| {
                record.external_session_id.as_deref() == Some(thread_id)
                    && record.codex_thread_account_generation.unwrap_or(0) == generation
            })
    }

    /// Generates the next sequential message id for this `AppState`.
    /// Message ids are monotonic within the app (not per-session) so
    /// deltas that reference a message id are unambiguous across all
    /// SSE streams.
    pub(crate) fn allocate_message_id(&self) -> String {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        inner.next_message_id()
    }

    /// Binds the agent-assigned external session id to a TermAl
    /// session record unconditionally. Mostly used by startup
    /// discovery paths where no runtime is active yet — live agent
    /// callbacks should use
    /// [`Self::set_external_session_id_if_runtime_matches`] instead.
    pub(crate) fn set_external_session_id(
        &self,
        session_id: &str,
        external_session_id: String,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        let generation = self.codex_account.account_generation();
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let previous_thread = record.external_session_id.clone();
        set_record_external_session_id(record, Some(external_session_id));
        stamp_new_codex_thread_generation(record, previous_thread, generation);
        if inner.sessions[index]
            .session
            .agent
            .supports_codex_prompt_settings()
        {
            let external_session_id = inner.sessions[index].external_session_id.clone();
            inner.allow_discovered_codex_thread(external_session_id.as_deref());
        }
        self.commit_locked(&mut inner)?;
        Ok(())
    }

    /// Sets external session ID only if the session still belongs to the expected runtime.
    ///
    /// Returns the applied/skipped outcome, or `Err` when commit/persistence
    /// fails after the in-memory mutation has begun. This avoids the TOCTOU gap of a separate
    /// `session_matches_runtime_token` check followed by `set_external_session_id`.
    pub(crate) fn set_external_session_id_if_runtime_matches(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        external_session_id: String,
    ) -> Result<RuntimeMatchOutcome> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(RuntimeMatchOutcome::SessionMissing);
        };
        let generation = self.codex_account.account_generation();
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if !record.runtime.matches_runtime_token(token) {
            return Ok(RuntimeMatchOutcome::RuntimeMismatch);
        }
        let previous_thread = record.external_session_id.clone();
        set_record_external_session_id(record, Some(external_session_id));
        stamp_new_codex_thread_generation(record, previous_thread, generation);
        if inner.sessions[index]
            .session
            .agent
            .supports_codex_prompt_settings()
        {
            let external_session_id = inner.sessions[index].external_session_id.clone();
            inner.allow_discovered_codex_thread(external_session_id.as_deref());
        }
        self.commit_locked(&mut inner)?;
        Ok(RuntimeMatchOutcome::Applied)
    }

    /// Clears external session ID when the expected runtime still owns the session.
    ///
    /// When `suppress_rediscovery` is `true` and the session agent supports Codex
    /// prompt settings, the cleared thread ID is added to the ignored-discovery
    /// set so it does not resurface as a new imported session. Pass `true` for
    /// newly created threads (`thread/start`) that would otherwise be orphaned,
    /// and `false` for resumed pre-existing threads (`thread/resume`) whose
    /// discovery state should be preserved.
    pub(crate) fn clear_external_session_id_if_runtime_matches(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        external_session_id: &str,
        suppress_rediscovery: bool,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if !record.runtime.matches_runtime_token(token) {
            return Ok(());
        }
        if record.external_session_id.as_deref() != Some(external_session_id) {
            return Ok(());
        }

        let should_ignore_thread =
            suppress_rediscovery && record.session.agent.supports_codex_prompt_settings();
        set_record_external_session_id(record, None);
        if should_ignore_thread {
            inner.ignore_discovered_codex_thread(Some(external_session_id));
        }
        self.commit_locked(&mut inner)?;
        Ok(())
    }

    /// Adds a Codex `threadId` to the ignored-discovery set without
    /// requiring a live session.
    ///
    /// Used when a newly created thread (`thread/start`) cannot be
    /// bound back to its session because the session was stopped or
    /// rebound while thread setup was in flight (see
    /// [`Self::set_external_session_id_if_runtime_matches`] returning
    /// `SessionMissing`/`RuntimeMismatch`). The Codex app-server has
    /// already written the thread to disk, so without this it would
    /// resurface as a fresh imported session on the next startup
    /// discovery scan — the delegation-child re-import leak, where a
    /// fast-reaped reviewer child leaves an orphaned thread that
    /// `import_discovered_codex_threads` turns into a visible,
    /// unlinked top-level session. Unlike
    /// [`Self::clear_external_session_id_if_runtime_matches`] this does
    /// not look up the session (it may be gone) and only touches the
    /// ignore set.
    pub(crate) fn suppress_orphaned_codex_thread(&self, thread_id: &str) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        inner.ignore_discovered_codex_thread(Some(thread_id));
        self.commit_locked(&mut inner)?;
        Ok(())
    }

    /// Stamps the per-session Codex thread state when the RuntimeToken
    /// still matches the current Codex runtime.
    ///
    /// Invoked from the shared Codex runtime's event dispatcher on
    /// `thread/started`, `thread/resumed`, and similar lifecycle
    /// notifications. The `_if_runtime_matches` guard ensures a
    /// stale notification from a prior app-server cannot overwrite
    /// the thread state owned by the current runtime (see
    /// `codex/shared_mgr.rs` for why the shared runtime can be
    /// replaced mid-flight).
    pub(crate) fn set_codex_thread_state_if_runtime_matches(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        thread_state: CodexThreadState,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if !record.runtime.matches_runtime_token(token) {
            return Ok(());
        }
        if record.runtime_stop_in_progress {
            return Ok(());
        }

        let next_state = normalized_codex_thread_state(
            record.session.agent,
            record.external_session_id.as_deref(),
            Some(thread_state),
        );
        if record.session.codex_thread_state == next_state {
            return Ok(());
        }

        record.session.codex_thread_state = next_state;
        self.commit_locked(&mut inner)?;
        Ok(())
    }

    /// Shows the session's thread as archived on the word of a refused
    /// resume, while the turn that sent that resume still owns the session
    /// and `thread_id` is still its thread. Both are checked under the lock
    /// that writes the state: a stop, a restore and a new prompt may have
    /// come since the refusal was read.
    pub(crate) fn mark_codex_thread_archived_for_turn(
        &self,
        session_id: &str,
        token: &RuntimeToken,
        thread_id: &str,
        active_turn_generation: u64,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if !record.runtime.matches_runtime_token(token)
            || record.runtime_stop_in_progress
            || record.active_turn_generation != active_turn_generation
            || record.external_session_id.as_deref() != Some(thread_id)
        {
            return Ok(());
        }

        let next_state = normalized_codex_thread_state(
            record.session.agent,
            record.external_session_id.as_deref(),
            Some(CodexThreadState::Archived),
        );
        if record.session.codex_thread_state == next_state {
            return Ok(());
        }

        record.session.codex_thread_state = next_state;
        self.commit_locked(&mut inner)?;
        Ok(())
    }
}
