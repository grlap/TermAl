// Session-message mutation helpers — the five `AppState` methods that
// every runtime event handler ultimately calls to add to or modify a
// session transcript. Each method follows the same two-step pattern:
// mutate `SessionRecord.session.messages` and enqueue its matching typed
// `DeltaEvent` (see `src/wire/delta.rs`) in the same state-mutex critical section.
// The ordered broadcaster serializes it after the lock is released.
//
// Three of the five participate in streaming-text reconciliation.
// `append_text_delta` and `replace_text_message` are driven by the
// `TurnRecorder` trait via `recorder_text_delta` and
// `recorder_replace_streaming_text` (see `src/turn/recorders.rs`);
// `finish_streaming_text` is recorder-local and just clears the open
// message id so the next event starts a fresh one. `append_text_delta`
// lazily creates a placeholder `Message::Text` when the message_id is
// unknown — used when a delta arrives before any explicit "message
// start" event. `replace_text_message` rewrites the open streaming text
// wholesale when the agent's `message_stop` payload diverges from the
// streamed delta draft.
//
// `upsert_command_message` and `upsert_parallel_agents_message` use
// `message_id` as a stable upsert key: the first call creates a
// `Message::Command` / `Message::ParallelAgents`, later calls with the
// same id mutate that same message in place so an in-progress command
// can update its output/status without allocating a new message. The
// recorder layer (`recorder_command_started` / `recorder_command_completed`
// / `recorder_upsert_parallel_agents`) assigns and remembers the key.
//
// `message_id` is the stable identifier carried on every SSE event;
// `message_index` is the current position in `session.messages` (a
// shifting projection — today the vec is append-only so it's stable,
// but any future reorder would invalidate it). Each mutation may also
// update `session.preview` (the sidebar summary); pending-interaction
// callers rely on `latest_pending_interaction_preview` from
// `src/session/interaction.rs` to override the preview when an approval
// / user-input / elicitation is outstanding.
//
// Runtime dispatch paths: Claude NDJSON in
// `src/claude/turn_processing.rs`, Codex
// app-server events in `src/codex/events.rs`, ACP session updates in
// `src/acp/` — all reach these through the trait-backed recorders.

use crate::messages::{
    cached_message_index_on_record, global_message_index, insert_message_on_record,
    message_index_on_record, push_message_on_record, session_message_count,
};
use crate::state::AppState;
#[cfg(test)]
use crate::state::sse_broadcast::TEST_AFTER_TEXT_COMMIT;
use crate::turns::{infer_command_output_language, make_preview, shell_language, stamp_now};
use crate::wire::{
    Author, CommandStatus, DeltaEvent, Message, ParallelAgentProgress, SessionLiveActivity,
    SessionStatus, parallel_agents_preview_text,
};
use anyhow::{Result, anyhow};

impl AppState {
    /// Appends a new `Message` variant to the session transcript. Allocates
    /// no message id itself — the caller provides one via
    /// `Message::id()`. Updates `session.preview` from the message body
    /// (via `Message::preview_text`), flips `session.status` to `Approval`
    /// only when the new message is a pending interaction request, and
    /// publishes a `DeltaEvent::MessageCreated`. Already-resolved audit
    /// cards remain visible without parking the session. Called by every
    /// recorder `push_*` path (see `src/turn/recorders.rs`) for whole-block
    /// events (text, thinking, diff, approval, subagent result, etc.).
    pub(crate) fn push_message(&self, session_id: &str, message: Message) -> Result<()> {
        // The broader predicate is deliberate here: parent delegation
        // summaries should refresh for a newly recorded resolved audit card
        // as well as for a card that is still waiting on the operator.
        let should_refresh_delegation = message.is_interaction_request();
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (
            revision,
            message,
            message_index,
            message_count,
            preview,
            status,
            session_mutation_stamp,
            session_seq,
        ) = {
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
            let (
                message_index,
                message_count,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            ) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                if let Some(next_preview) = message
                    .preview_text()
                    .filter(|_| record.runtime_projection_allowed())
                {
                    record.session.preview = next_preview;
                }
                // Only a request that is actually waiting parks the session
                // in Approval; a card recorded already resolved (e.g. an
                // unattended AskUserQuestion TermAl self-resolved) must not.
                if message.is_pending_interaction_request() && record.runtime_projection_allowed() {
                    record.session.status = SessionStatus::Approval;
                }
                let message_index = push_message_on_record(record, message.clone());
                (
                    global_message_index(record, message_index),
                    session_message_count(record),
                    record.session.preview.clone(),
                    record.session.status,
                    record.mutation_stamp,
                    record.next_body_delta_seq(message.id()),
                )
            };
            let revision = self.commit_persisted_delta_locked(&mut inner)?;
            (
                revision,
                message,
                message_index,
                message_count,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            )
        };

        self.publish_delta_locked(
            &inner,
            DeltaEvent::MessageCreated {
                revision,
                session_id: session_id.to_owned(),
                message_id: message.id().to_owned(),
                message_index,
                message_count,
                message,
                preview,
                status,
                session_queue: None,
                session_mutation_stamp: Some(session_mutation_stamp),
                session_seq: Some(session_seq),
                body_seq_epoch: Some(self.server_instance_id.clone()),
            },
        );
        drop(inner);
        if should_refresh_delegation {
            if let Err(err) = self.refresh_delegation_for_child_session(session_id) {
                eprintln!(
                    "state warning> failed to refresh delegation after interaction request: {err:#}"
                );
            }
        }
        Ok(())
    }

    /// Returns the last message ID.
    pub(crate) fn last_message_id(&self, session_id: &str) -> Result<Option<String>> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
        Ok(inner.sessions[index]
            .session
            .messages
            .last()
            .map(|message| message.id().to_owned()))
    }

    /// Inserts a message immediately before the message with
    /// `anchor_message_id`, preserving the existing message indices
    /// up to the anchor. Used by the Codex path that buffers subagent
    /// results and must flush them ahead of the final assistant
    /// reply. Errors if the anchor is not found in the session.
    pub(crate) fn insert_message_before(
        &self,
        session_id: &str,
        anchor_message_id: &str,
        message: Message,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (
            revision,
            message,
            message_index,
            message_count,
            preview,
            status,
            session_mutation_stamp,
            session_seq,
        ) = {
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
            let (
                message_index,
                message_count,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            ) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let anchor_index =
                    message_index_on_record(record, anchor_message_id).ok_or_else(|| {
                        anyhow!(
                            "session `{session_id}` anchor message `{anchor_message_id}` not found"
                        )
                    })?;
                // This insertion path is currently reserved for subagent-result messages that do
                // not contribute preview/status text. Keep the existing session preview/status in
                // the emitted delta unless a future caller explicitly broadens that contract.
                let message_index = insert_message_on_record(record, anchor_index, message.clone());
                (
                    global_message_index(record, message_index),
                    session_message_count(record),
                    record.session.preview.clone(),
                    record.session.status,
                    record.mutation_stamp,
                    record.next_body_delta_seq(message.id()),
                )
            };
            let revision = self.commit_persisted_delta_locked(&mut inner)?;
            (
                revision,
                message,
                message_index,
                message_count,
                preview,
                status,
                session_mutation_stamp,
                session_seq,
            )
        };

        self.publish_delta_locked(
            &inner,
            DeltaEvent::MessageCreated {
                revision,
                session_id: session_id.to_owned(),
                message_id: message.id().to_owned(),
                message_index,
                message_count,
                message,
                preview,
                status,
                session_queue: None,
                session_mutation_stamp: Some(session_mutation_stamp),
                session_seq: Some(session_seq),
                body_seq_epoch: Some(self.server_instance_id.clone()),
            },
        );
        drop(inner);
        Ok(())
    }

    /// Appends `delta` to the in-flight streaming `Message::Text` identified
    /// by `message_id` and publishes a `DeltaEvent::TextDelta`. The target
    /// message must already exist and be a `Text` variant — the lazy
    /// placeholder creation happens one layer up in
    /// `recorder_text_delta` (see `src/turn/recorders.rs`), which pushes an
    /// empty `Message::Text` on the first delta of a turn and reuses
    /// that id for every subsequent delta. Each event carries the UTF-8
    /// byte length of the pre-append text so clients can reject a later
    /// chunk when an earlier SSE delta was missed instead of corrupting
    /// the draft. Refreshes `session.preview` from the growing text when
    /// non-empty. Called from every runtime's
    /// streaming-text path (Claude NDJSON in
    /// `src/claude/turn_processing.rs`, Codex
    /// reasoning/assistant deltas in `src/codex/events.rs`, ACP
    /// `text_delta` in `src/acp/session_update.rs`).
    pub(crate) fn append_text_delta(
        &self,
        session_id: &str,
        message_id: &str,
        delta: &str,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (
            preview,
            revision,
            message_index,
            message_count,
            text_start_byte,
            session_mutation_stamp,
            session_seq,
        ) = {
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
            let mut preview = None;
            let (
                message_index,
                message_count,
                text_start_byte,
                session_mutation_stamp,
                session_seq,
            ) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let message_index =
                    message_index_on_record(record, message_id).ok_or_else(|| {
                        anyhow!("session `{session_id}` message `{message_id}` not found")
                    })?;
                let projection_allowed = record.runtime_projection_allowed();
                let session = &mut record.session;

                let Some(message) = session.messages.get_mut(message_index) else {
                    return Err(anyhow!(
                        "session `{session_id}` message index `{message_index}` is out of bounds"
                    ));
                };
                let text_start_byte = match message {
                    Message::Text { id, text, .. } if id == message_id => {
                        let text_start_byte = text.len();
                        text.push_str(delta);
                        let trimmed = text.trim();
                        if !trimmed.is_empty() && projection_allowed {
                            preview = Some(make_preview(trimmed));
                        }
                        text_start_byte
                    }
                    _ => {
                        return Err(anyhow!(
                            "session `{session_id}` message `{message_id}` is not a text message"
                        ));
                    }
                };

                if let Some(next_preview) = preview.as_ref() {
                    session.preview = next_preview.clone();
                }
                (
                    global_message_index(record, message_index),
                    session_message_count(record),
                    text_start_byte,
                    record.mutation_stamp,
                    record.next_body_delta_seq(message_id),
                )
            };
            let revision = self.commit_delta_locked(&mut inner)?;
            (
                preview,
                revision,
                message_index,
                message_count,
                text_start_byte,
                session_mutation_stamp,
                session_seq,
            )
        };

        self.publish_delta_locked(
            &inner,
            DeltaEvent::TextDelta {
                revision,
                session_id: session_id.to_owned(),
                message_id: message_id.to_owned(),
                message_index,
                message_count,
                text_start_byte,
                delta: delta.to_owned(),
                preview,
                session_mutation_stamp: Some(session_mutation_stamp),
                session_seq: Some(session_seq),
                body_seq_epoch: Some(self.server_instance_id.clone()),
            },
        );

        drop(inner);

        #[cfg(test)]
        TEST_AFTER_TEXT_COMMIT.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });

        Ok(())
    }

    /// Replaces the full body of an existing streaming `Message::Text`
    /// with `text` (clearing the accumulated deltas) and publishes a
    /// `DeltaEvent::TextReplace`. Used when the agent emits a completed
    /// `message_stop` payload whose text diverges from what the deltas
    /// streamed — the recorder reconciliation in
    /// `recorder_replace_streaming_text` (see `src/turn/recorders.rs`)
    /// forwards that authoritative text here. Errors if the message is
    /// not a `Text` variant. Refreshes `session.preview` from the
    /// replacement when non-empty. Called from the same runtime paths as
    /// `append_text_delta` when their message-stop handler detects a
    /// mismatch.
    pub(crate) fn replace_text_message(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        self.replace_text_message_inner(session_id, message_id, text, false)
    }

    /// Publishes repair text only if the target still holds that exact body.
    /// The check and publication revision allocation share the state lock.
    pub(crate) fn republish_unchanged_text_message(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<()> {
        self.replace_text_message_inner(session_id, message_id, text, true)
    }

    fn replace_text_message_inner(
        &self,
        session_id: &str,
        message_id: &str,
        text: &str,
        only_if_unchanged: bool,
    ) -> Result<()> {
        // One guard for the whole call, taken first. Under it, in order: the
        // unchanged check, the mutation, the body sequence, the commit and
        // the enqueue. A failed check returns before any of the others.
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (
            preview,
            revision,
            message_index,
            message_count,
            replacement_text,
            session_mutation_stamp,
            session_seq,
        ) = {
            let Some(index) = inner.find_session_index(session_id) else {
                return if only_if_unchanged {
                    Ok(())
                } else {
                    Err(anyhow!("session `{session_id}` not found"))
                };
            };
            if only_if_unchanged {
                // A repair-only rejection must not stamp the record as dirty.
                // This immutable check stays under the same lock as publication.
                let record = inner
                    .session_by_index(index)
                    .expect("session index should be valid");
                let message = cached_message_index_on_record(record, message_id)
                    .or_else(|| {
                        record
                            .session
                            .messages
                            .iter()
                            .position(|message| message.id() == message_id)
                    })
                    .and_then(|message_index| record.session.messages.get(message_index));
                if !matches!(message, Some(Message::Text { id, text: current_text, .. })
                    if id == message_id && current_text == text)
                {
                    return Ok(());
                }
            }
            let mut preview = None;
            let (message_index, message_count, session_mutation_stamp, session_seq) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let message_index =
                    message_index_on_record(record, message_id).ok_or_else(|| {
                        anyhow!("session `{session_id}` message `{message_id}` not found")
                    })?;
                let projection_allowed = record.runtime_projection_allowed();
                let session = &mut record.session;

                let Some(message) = session.messages.get_mut(message_index) else {
                    return Err(anyhow!(
                        "session `{session_id}` message index `{message_index}` is out of bounds"
                    ));
                };
                match message {
                    Message::Text {
                        id,
                        text: current_text,
                        ..
                    } if id == message_id => {
                        // Reallocate on replacement so a large streamed draft
                        // replaced by shorter canonical text releases its old
                        // heap allocation to match `resident_bytes()`.
                        *current_text = text.to_owned();
                        let trimmed = current_text.trim();
                        if !trimmed.is_empty() && projection_allowed {
                            preview = Some(make_preview(trimmed));
                        }
                    }
                    _ => {
                        return Err(anyhow!(
                            "session `{session_id}` message `{message_id}` is not a text message"
                        ));
                    }
                }

                if let Some(next_preview) = preview.as_ref() {
                    session.preview = next_preview.clone();
                }
                (
                    global_message_index(record, message_index),
                    session_message_count(record),
                    record.mutation_stamp,
                    record.next_body_delta_seq(message_id),
                )
            };
            let revision = self.commit_delta_locked(&mut inner)?;
            (
                preview,
                revision,
                message_index,
                message_count,
                text.to_owned(),
                session_mutation_stamp,
                session_seq,
            )
        };

        self.publish_delta_locked(
            &inner,
            DeltaEvent::TextReplace {
                revision,
                session_id: session_id.to_owned(),
                message_id: message_id.to_owned(),
                message_index,
                message_count,
                text: replacement_text,
                preview,
                session_mutation_stamp: Some(session_mutation_stamp),
                session_seq: Some(session_seq),
                body_seq_epoch: Some(self.server_instance_id.clone()),
            },
        );

        drop(inner);
        Ok(())
    }

    /// Creates or mutates a `Message::Command` keyed by `message_id`.
    /// On first call for an id the method allocates a fresh command
    /// message and publishes `DeltaEvent::MessageCreated`; subsequent
    /// calls with the same id overwrite command / output / status in
    /// place and publish `DeltaEvent::CommandUpdate`. Output language is
    /// inferred from the command string. Updates `session.preview`
    /// based on status (`Running` / `Success` / `Error`). Called from
    /// `recorder_command_started` and `recorder_command_completed`
    /// (see `src/turn/recorders.rs`), which drive it from the Claude `bash`
    /// tool, Codex exec events, and ACP tool-call updates.
    pub(crate) fn upsert_command_message(
        &self,
        session_id: &str,
        message_id: &str,
        command: &str,
        output: &str,
        status: CommandStatus,
    ) -> Result<()> {
        let command_language = Some(shell_language().to_owned());
        let output_language = infer_command_output_language(command).map(str::to_owned);

        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (
            preview,
            revision,
            message_index,
            message_count,
            created_message,
            session_status,
            session_mutation_stamp,
            session_seq,
        ) = {
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
            let (
                message_index,
                message_count,
                created_message,
                preview,
                session_status,
                session_mutation_stamp,
                session_seq,
            ) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let (message_index, created_message) = if let Some(message_index) =
                    message_index_on_record(record, message_id)
                {
                    let Some(message) = record.session.messages.get_mut(message_index) else {
                        return Err(anyhow!(
                            "session `{session_id}` message index `{message_index}` is out of bounds"
                        ));
                    };
                    match message {
                        Message::Command {
                            id,
                            command: existing_command,
                            command_language: existing_command_language,
                            output: existing_output,
                            output_language: existing_output_language,
                            status: existing_status,
                            ..
                        } if id == message_id => {
                            *existing_command = command.to_owned();
                            *existing_command_language = command_language.clone();
                            *existing_output = output.to_owned();
                            *existing_output_language = output_language.clone();
                            *existing_status = status;
                            (message_index, None)
                        }
                        _ => {
                            return Err(anyhow!(
                                "session `{session_id}` message `{message_id}` is not a command message"
                            ));
                        }
                    }
                } else {
                    let message = Message::Command {
                        id: message_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        command: command.to_owned(),
                        command_language: command_language.clone(),
                        output: output.to_owned(),
                        output_language: output_language.clone(),
                        status,
                    };
                    let message_index = push_message_on_record(record, message.clone());
                    (message_index, Some(message))
                };

                let preview = match status {
                    CommandStatus::Running => make_preview(&format!("Running {command}")),
                    CommandStatus::Success => {
                        if output.trim().is_empty() {
                            make_preview(&format!("Completed {command}"))
                        } else {
                            make_preview(output.trim())
                        }
                    }
                    CommandStatus::Error => {
                        if output.trim().is_empty() {
                            make_preview(&format!("Command failed: {command}"))
                        } else {
                            make_preview(output.trim())
                        }
                    }
                };
                let preview = record.runtime_preview(preview);
                record.session.preview = preview.clone();
                if record.session.status == SessionStatus::Active {
                    let activity =
                        record
                            .session
                            .live_activity
                            .get_or_insert_with(|| SessionLiveActivity {
                                prompt: String::new(),
                                command: None,
                                command_status: None,
                            });
                    activity.command = Some(command.to_owned());
                    activity.command_status = Some(status);
                }
                (
                    global_message_index(record, message_index),
                    session_message_count(record),
                    created_message,
                    preview,
                    record.session.status,
                    record.mutation_stamp,
                    record.next_body_delta_seq(message_id),
                )
            };
            let revision = if created_message.is_some() {
                self.commit_persisted_delta_locked(&mut inner)?
            } else {
                self.commit_delta_locked(&mut inner)?
            };
            (
                preview,
                revision,
                message_index,
                message_count,
                created_message,
                session_status,
                session_mutation_stamp,
                session_seq,
            )
        };

        if let Some(message) = created_message {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id: session_id.to_owned(),
                    message_id: message_id.to_owned(),
                    message_index,
                    message_count,
                    message,
                    preview,
                    status: session_status,
                    session_queue: None,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            );
        } else {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::CommandUpdate {
                    revision,
                    session_id: session_id.to_owned(),
                    message_id: message_id.to_owned(),
                    message_index,
                    message_count,
                    command: command.to_owned(),
                    command_language,
                    output: output.to_owned(),
                    output_language,
                    status,
                    preview,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            );
        }

        drop(inner);
        Ok(())
    }

    pub(crate) fn codex_command_card_running(
        &self,
        session_id: &str,
        message_id: &str,
        command: &str,
    ) -> bool {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return false;
        };
        let record = &mut inner.sessions[index];
        message_index_on_record(record, message_id).and_then(|i| record.session.messages.get(i))
            .is_some_and(|message| matches!(message, Message::Command { command: original, status: CommandStatus::Running, .. } if original == command))
    }

    /// A carried provider item can finish while another turn owns live activity.
    /// Update the original retained body without manufacturing a new card or
    /// publishing a command delta that clients treat as live activity.
    pub(crate) fn finish_historical_command_message(
        &self,
        session_id: &str,
        message_id: &str,
        output: &str,
        status: CommandStatus,
    ) -> Result<()> {
        self.update_historical_command_message(session_id, message_id, output, status, false)
    }

    pub(crate) fn expire_launcher_card(&self, session_id: &str, message_id: &str) -> Result<()> {
        self.update_historical_command_message(
            session_id,
            message_id,
            "Launcher completion could not be confirmed before monitoring expired.",
            CommandStatus::Error,
            true,
        )
    }

    fn update_historical_command_message(
        &self,
        session_id: &str,
        message_id: &str,
        output: &str,
        status: CommandStatus,
        only_running: bool,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(());
        };
        let record = inner.session_mut_by_index(index).expect("session index");
        let Some(at) = message_index_on_record(record, message_id) else {
            return Ok(());
        };
        let Some(Message::Command {
            output: body,
            status: old,
            ..
        }) = record.session.messages.get_mut(at)
        else {
            return Ok(());
        };
        if (only_running && *old != CommandStatus::Running) || (*old == status && body == output) {
            return Ok(());
        }
        *body = output.to_owned();
        *old = status;
        record.next_body_delta_seq(message_id);
        self.commit_session_locked(&mut inner, session_id)?;
        Ok(())
    }

    /// Creates or mutates a `Message::ParallelAgents` keyed by
    /// `message_id`. First call for an id pushes a new parallel-agents
    /// message and publishes `DeltaEvent::MessageCreated`; later calls
    /// replace the `agents` vec in place and publish
    /// `DeltaEvent::ParallelAgentsUpdate`, so per-subagent status
    /// transitions never append duplicate messages. Refreshes
    /// `session.preview` from the subagent roster
    /// (`parallel_agents_preview_text`). Called from
    /// `recorder_upsert_parallel_agents` (see `src/turn/recorders.rs`) which
    /// currently only fires from Claude's `task` tool subagent
    /// progress tracking.
    pub(crate) fn upsert_parallel_agents_message(
        &self,
        session_id: &str,
        message_id: &str,
        agents: Vec<ParallelAgentProgress>,
    ) -> Result<()> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let (
            preview,
            revision,
            message_index,
            message_count,
            created_message,
            session_status,
            session_mutation_stamp,
            session_seq,
        ) = {
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| anyhow!("session `{session_id}` not found"))?;
            let (
                message_index,
                message_count,
                created_message,
                preview,
                session_status,
                session_mutation_stamp,
                session_seq,
            ) = {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");

                let (message_index, created_message) = if let Some(message_index) =
                    message_index_on_record(record, message_id)
                {
                    let Some(message) = record.session.messages.get_mut(message_index) else {
                        return Err(anyhow!(
                            "session `{session_id}` message index `{message_index}` is out of bounds"
                        ));
                    };
                    match message {
                        Message::ParallelAgents {
                            id,
                            agents: existing_agents,
                            ..
                        } if id == message_id => {
                            *existing_agents = agents.clone();
                            (message_index, None)
                        }
                        _ => {
                            return Err(anyhow!(
                                "session `{session_id}` message `{message_id}` is not a parallel-agents message"
                            ));
                        }
                    }
                } else {
                    let message = Message::ParallelAgents {
                        id: message_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        agents: agents.clone(),
                    };
                    let message_index = push_message_on_record(record, message.clone());
                    (message_index, Some(message))
                };

                let preview = record.runtime_preview(parallel_agents_preview_text(&agents));
                record.session.preview = preview.clone();
                (
                    global_message_index(record, message_index),
                    session_message_count(record),
                    created_message,
                    preview,
                    record.session.status,
                    record.mutation_stamp,
                    record.next_body_delta_seq(message_id),
                )
            };
            let revision = if created_message.is_some() {
                self.commit_persisted_delta_locked(&mut inner)?
            } else {
                self.commit_delta_locked(&mut inner)?
            };
            (
                preview,
                revision,
                message_index,
                message_count,
                created_message,
                session_status,
                session_mutation_stamp,
                session_seq,
            )
        };

        if let Some(message) = created_message {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id: session_id.to_owned(),
                    message_id: message_id.to_owned(),
                    message_index,
                    message_count,
                    message,
                    preview,
                    status: session_status,
                    session_queue: None,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            );
        } else {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::ParallelAgentsUpdate {
                    revision,
                    session_id: session_id.to_owned(),
                    message_id: message_id.to_owned(),
                    message_index,
                    message_count,
                    agents,
                    preview,
                    session_mutation_stamp: Some(session_mutation_stamp),
                    session_seq: Some(session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            );
        }

        drop(inner);
        Ok(())
    }
}
