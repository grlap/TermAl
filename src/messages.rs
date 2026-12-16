// Session message bookkeeping + Codex thread → Message conversion.
//
// The first half covers generic per-SessionRecord message operations:
// recovery after an interrupt, expiring/cancelling pending interaction
// messages when a session is stopped, failing running commands,
// index/insert/push helpers, and the active-turn file-change grace
// window bookkeeping that keeps late watcher events attached to the
// just-finished turn (see tests/file_changes.rs for the invariants).
//
// The second half covers rehydration of a Codex thread's history into
// TermAl's `Message` model: `codex_thread_messages_from_json` walks the
// per-turn JSON payload Codex emits, projecting each item (user_message,
// agent_message, reasoning, command, file_change, etc.) into the
// matching `Message` variant so a forked or imported Codex session
// renders in the transcript with the right shape. The projection also
// carries Codex-specific fallback markdown when an item has no direct
// Message counterpart.
//
// Extracted from state.rs so state.rs can stay focused on `StateInner`
// + commit_locked() + SSE broadcasting.

use crate::MessageSequence;
use crate::api::{FileChangeSummaryEntry, WorkspaceFileChangeKind};
use crate::diff_change_set_id;
use crate::file_event_attribution::FileChangeTrackingLifetime;
use crate::message_sequence::SequenceStamp;
use crate::state::{ACTIVE_TURN_FILE_CHANGE_GRACE, AppState, SessionRecord, StateInner};
use crate::turns::{
    infer_command_output_language, shell_language, short_file_name, stamp_now, summarize_error,
};
use crate::wire::{
    ApprovalDecision, Author, ChangeType, CommandStatus, DeltaEvent, InteractionRequestState,
    Message, SessionQueueDelta, SessionStatus,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

// Stop writes this exact assistant transcript message; delegation result
// synthesis treats the same text as a terminal sentinel rather than review
// output. Keep both call sites tied to this neutral message contract.
pub(crate) const SESSION_STOPPED_BY_USER_MESSAGE: &str = "Turn stopped by user.";
pub(crate) const SESSION_STOPPING_MESSAGE: &str = "Stopping current turn...";
pub(crate) const SESSION_IN_MEMORY_MESSAGE_LIMIT: usize = 64;
pub(crate) const SESSION_IN_MEMORY_MESSAGE_MAX_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const SESSION_PROMPT_HISTORY_LIMIT: usize = 64;
pub(crate) const SESSION_PROMPT_HISTORY_MAX_BYTES: usize = 512 * 1024;

/// Incremental per-session byte accounting for `SessionRecord.session.messages`.
///
/// Tracks per-entry sizes alongside the sequence's `SequenceStamp` so streaming
/// in-place mutations only re-measure dirty indices via `dirty_indices_since`,
/// appends measure only the inserted entry, and durable prefix trims subtract
/// evicted entries in O(evicted) without rescanning retained bodies.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResidentMessageBytes {
    stamp: Option<SequenceStamp>,
    entry_bytes: Vec<usize>,
    total_bytes: usize,
}

impl ResidentMessageBytes {
    pub(crate) fn from_messages(messages: &MessageSequence) -> Self {
        let mut accounting = Self::default();
        accounting.rebuild(messages);
        accounting
    }

    fn rebuild(&mut self, messages: &MessageSequence) {
        self.entry_bytes.clear();
        self.entry_bytes.reserve(messages.len());
        let mut total = 0_usize;
        for message in messages.iter() {
            let bytes = message.resident_bytes();
            self.entry_bytes.push(bytes);
            total = total.saturating_add(bytes);
        }
        self.total_bytes = total;
        self.stamp = Some(messages.stamp());
    }

    /// Rebinds the cached stamp identity after a copy-on-write row clone in
    /// O(1) without remeasuring any messages, preserving pending dirtiness
    /// across arbitrarily many successive row detaches.
    pub(crate) fn rebind_clone_lineage(&mut self, messages: &MessageSequence) {
        if let Some(stamp) = &mut self.stamp {
            messages.rebind_stamp_identity(stamp);
        }
    }

    /// Brings accounting up to date with `messages`, measuring only indices
    /// dirtied in place since the previous stamp when structure is unchanged.
    pub(crate) fn sync(&mut self, messages: &MessageSequence) -> usize {
        if let Some(stamp) = &self.stamp
            && self.entry_bytes.len() == messages.len()
        {
            match messages.dirty_indices_since_including_clone(stamp) {
                Ok(None) => {
                    let current = messages.stamp();
                    if *stamp != current {
                        self.stamp = Some(current);
                    }
                    return self.total_bytes;
                }
                Ok(Some(dirty_indices)) => {
                    for index in dirty_indices {
                        if let Some(message) = messages.get(index) {
                            let next = message.resident_bytes();
                            let prev = std::mem::replace(&mut self.entry_bytes[index], next);
                            self.total_bytes =
                                self.total_bytes.saturating_sub(prev).saturating_add(next);
                        }
                    }
                    self.stamp = Some(messages.stamp());
                    return self.total_bytes;
                }
                Err(()) => {}
            }
        }
        if messages.is_empty() {
            self.entry_bytes.clear();
            self.entry_bytes.shrink_to_fit();
            self.total_bytes = 0;
            self.stamp = Some(messages.stamp());
            return 0;
        }
        self.rebuild(messages);
        self.total_bytes
    }

    pub(crate) fn record_insert(
        &mut self,
        index: usize,
        inserted_bytes: usize,
        new_stamp: SequenceStamp,
    ) {
        self.entry_bytes.insert(index, inserted_bytes);
        self.total_bytes = self.total_bytes.saturating_add(inserted_bytes);
        self.stamp = Some(new_stamp);
    }

    pub(crate) fn record_remove(&mut self, index: usize, new_stamp: SequenceStamp) {
        if index < self.entry_bytes.len() {
            let removed = self.entry_bytes.remove(index);
            self.total_bytes = self.total_bytes.saturating_sub(removed);
            self.stamp = Some(new_stamp);
        } else {
            self.stamp = None;
        }
    }

    fn prefix_eviction_plan(
        &mut self,
        messages: &MessageSequence,
        max_messages: usize,
        max_bytes: usize,
    ) -> (usize, usize) {
        self.sync(messages);
        let len = self.entry_bytes.len();
        let mut remove_count = len.saturating_sub(max_messages);
        let mut remaining_bytes = self.total_bytes;
        for &bytes in &self.entry_bytes[..remove_count] {
            remaining_bytes = remaining_bytes.saturating_sub(bytes);
        }
        while remove_count < len && remaining_bytes > max_bytes {
            remaining_bytes = remaining_bytes.saturating_sub(self.entry_bytes[remove_count]);
            remove_count += 1;
        }
        (remove_count, remaining_bytes)
    }

    fn record_prefix_eviction(
        &mut self,
        remove_count: usize,
        remaining_bytes: usize,
        new_stamp: SequenceStamp,
    ) {
        if remove_count >= self.entry_bytes.len() {
            self.entry_bytes = Vec::new();
            self.total_bytes = 0;
        } else {
            self.entry_bytes.drain(..remove_count);
            self.total_bytes = remaining_bytes;
        }
        self.stamp = Some(new_stamp);
    }

    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// Computes the complete prefix length to evict from `messages` so the retained
/// suffix stays within both `max_messages` and `max_bytes`.
pub(crate) fn prefix_eviction_count_for_budget(
    messages: &[Message],
    max_messages: usize,
    max_bytes: usize,
) -> usize {
    let mut entry_bytes = Vec::with_capacity(messages.len());
    let mut total_bytes = 0_usize;
    for message in messages {
        let bytes = message.resident_bytes();
        entry_bytes.push(bytes);
        total_bytes = total_bytes.saturating_add(bytes);
    }
    let mut remove_count = messages.len().saturating_sub(max_messages);
    let mut remaining_bytes = total_bytes;
    for &bytes in &entry_bytes[..remove_count] {
        remaining_bytes = remaining_bytes.saturating_sub(bytes);
    }
    while remove_count < entry_bytes.len() && remaining_bytes > max_bytes {
        remaining_bytes = remaining_bytes.saturating_sub(entry_bytes[remove_count]);
        remove_count += 1;
    }
    remove_count
}

/// Returns the transcript count carried by session-scoped SSE deltas.
pub(crate) fn session_message_count(record: &SessionRecord) -> u32 {
    debug_assert!(
        record
            .message_start_index
            .saturating_add(record.session.messages.len())
            <= u32::MAX as usize,
        "session transcript length exceeded the wire messageCount range"
    );
    let retained_end = u32::try_from(
        record
            .message_start_index
            .saturating_add(record.session.messages.len()),
    )
    .unwrap_or(u32::MAX);
    if record.session.messages_loaded {
        retained_end
    } else {
        record.session.message_count.max(retained_end)
    }
}

pub(crate) fn global_message_index(record: &SessionRecord, local_message_index: usize) -> usize {
    record
        .message_start_index
        .saturating_add(local_message_index)
}

pub(crate) fn sync_retained_transcript_metadata(record: &mut SessionRecord) {
    let retained_end = record
        .message_start_index
        .saturating_add(record.session.messages.len());
    record.session.message_count = u32::try_from(retained_end).unwrap_or(u32::MAX);
    record.session.messages_loaded = record.message_start_index == 0;
}

#[cfg(test)]
pub(crate) fn trim_retained_session_messages(record: &mut SessionRecord, limit: usize) {
    drop(detach_retained_session_messages(record, limit));
}

/// Replaces the resident window without destroying its previous storage.
/// A shared-state caller drops that storage after releasing StateInner.
pub(crate) fn detach_retained_session_messages(
    record: &mut SessionRecord,
    limit: usize,
) -> Option<(MessageSequence, HashMap<String, usize>)> {
    let max_bytes = if limit == 0 {
        0
    } else {
        SESSION_IN_MEMORY_MESSAGE_MAX_BYTES
    };
    detach_retained_session_messages_with_budget(record, limit, max_bytes)
}

/// Evicts the shortest complete durable prefix needed to satisfy both
/// `max_messages` and `max_bytes`, returning the detached storage so a
/// shared-state caller can drop it after releasing `StateInner`.
pub(crate) fn detach_retained_session_messages_with_budget(
    record: &mut SessionRecord,
    max_messages: usize,
    max_bytes: usize,
) -> Option<(MessageSequence, HashMap<String, usize>)> {
    let (remove_count, remaining_bytes) = record.resident_message_bytes.prefix_eviction_plan(
        &record.session.messages,
        max_messages,
        max_bytes,
    );
    if remove_count == 0 {
        if max_messages == 0
            && record.session.messages.is_empty()
            && record.message_start_index > 0
        {
            record.transcript_fully_cold = true;
        }
        return None;
    }
    let retained = record.session.messages.window(remove_count..);
    let retired = std::mem::replace(&mut record.session.messages, retained);
    record.message_start_index = record.message_start_index.saturating_add(remove_count);
    let positions = build_message_positions(&record.session.messages);
    let retired_positions = std::mem::replace(&mut record.message_positions, positions);
    record.session.messages_loaded = false;
    record.resident_message_bytes.record_prefix_eviction(
        remove_count,
        remaining_bytes,
        record.session.messages.stamp(),
    );
    record.transcript_fully_cold = max_messages == 0 && record.message_start_index > 0;
    Some((retired, retired_positions))
}

pub(crate) fn normalize_prompt_history(prompts: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut history = Vec::new();
    let mut retained_bytes = 0_usize;
    for prompt in prompts {
        let prompt = prompt.trim();
        if prompt.is_empty() || prompt.len() > SESSION_PROMPT_HISTORY_MAX_BYTES {
            continue;
        }
        let prompt = prompt.to_owned();
        retained_bytes = retained_bytes.saturating_add(prompt.len());
        history.push(prompt);
        while history.len() > SESSION_PROMPT_HISTORY_LIMIT
            || retained_bytes > SESSION_PROMPT_HISTORY_MAX_BYTES
        {
            retained_bytes = retained_bytes.saturating_sub(history.remove(0).len());
        }
    }
    history
}

pub(crate) fn prompt_history_from_messages<'a, I>(messages: I) -> Vec<String>
where
    I: IntoIterator<Item = &'a Message>,
    I::IntoIter: DoubleEndedIterator,
{
    let mut history = Vec::with_capacity(SESSION_PROMPT_HISTORY_LIMIT);
    let mut retained_bytes = 0_usize;
    for prompt in messages
        .into_iter()
        .rev()
        .filter_map(Message::user_prompt_text)
    {
        let prompt = prompt.trim();
        if prompt.is_empty() || prompt.len() > SESSION_PROMPT_HISTORY_MAX_BYTES {
            continue;
        }
        if history.len() >= SESSION_PROMPT_HISTORY_LIMIT
            || retained_bytes.saturating_add(prompt.len()) > SESSION_PROMPT_HISTORY_MAX_BYTES
        {
            break;
        }
        retained_bytes = retained_bytes.saturating_add(prompt.len());
        history.push(prompt.to_owned());
    }
    history.reverse();
    history
}

fn set_prompt_history_on_record(record: &mut SessionRecord, prompt_history: Vec<String>) {
    if record.session.prompt_history == prompt_history {
        return;
    }
    record.session.prompt_history = prompt_history;
    record.prompt_history_mutation_stamp = record.mutation_stamp;
}

fn append_prompt_history(record: &mut SessionRecord, prompt: &str) {
    let prompts = record
        .session
        .prompt_history
        .iter()
        .cloned()
        .chain(std::iter::once(prompt.to_owned()));
    set_prompt_history_on_record(record, normalize_prompt_history(prompts));
}

pub(crate) struct InterruptedSessionRecovery {
    pub(crate) text: String,
    pub(crate) expanded_text: Option<String>,
}

pub(crate) fn session_needs_interruption_recovery(record: &SessionRecord) -> bool {
    matches!(
        record.session.status,
        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
    ) || record.engram.unadmitted_active_turn.is_some()
}

/// Recovers interrupted session record, including observation custody whose
/// process-local adoption marker deliberately does not survive a restart.
pub(crate) fn recover_interrupted_session_record(
    record: &mut SessionRecord,
) -> Option<InterruptedSessionRecovery> {
    if !session_needs_interruption_recovery(record) {
        return None;
    }

    let interrupted_interaction_count =
        expire_pending_interaction_messages(&mut record.session.messages);
    fail_running_command_messages(&mut record.session.messages);

    let mut notice = if record.session.status == SessionStatus::Stopping {
        "TermAl restarted while this session was stopping. The interrupted turn was recovered as an error; send another prompt to continue.".to_owned()
    } else if interrupted_interaction_count > 0 || record.session.status == SessionStatus::Approval
    {
        "TermAl restarted while this session was waiting for approval or input. That request expired. Send another prompt to continue.".to_owned()
    } else {
        "TermAl restarted before this turn finished. The last response may be incomplete. Send another prompt to continue.".to_owned()
    };

    let queued_count = record.queued_prompts.len();
    if queued_count > 0 {
        let noun = if queued_count == 1 {
            "prompt remains"
        } else {
            "prompts remain"
        };
        notice.push_str(&format!(" {queued_count} queued {noun} saved."));
    }

    // No closing capture occurred before the crash. Preserve the original
    // observation facts in the existing recovery transcript, with an explicit
    // non-report disposition, rather than fabricating a closing scope or
    // allowing the next adoption to replace the only copy silently.
    let expanded_text = record.engram.unadmitted_active_turn.take().map(|trace| {
        notice.push_str(&format!(
            " Runtime-started turn {} was not reported to Engram because the host restarted before its closing capture. Its retained observations remain uncredited; details are in this recovery notice.",
            trace.host_turn_ref
        ));
        serde_json::to_string_pretty(&trace).unwrap_or_else(|_| format!("{trace:#?}"))
    });
    Some(InterruptedSessionRecovery {
        text: notice,
        expanded_text,
    })
}

// Select through shared references before obtaining a mutable body. A
// no-op recovery/stop scan must not detach every retained persistence body.
pub(crate) trait MutableMessages {
    fn matching_mut(
        &mut self,
        predicate: fn(&Message) -> bool,
    ) -> impl Iterator<Item = (usize, &mut Message)>;
}
impl MutableMessages for MessageSequence {
    fn matching_mut(
        &mut self,
        predicate: fn(&Message) -> bool,
    ) -> impl Iterator<Item = (usize, &mut Message)> {
        MessageSequence::matching_mut(self, predicate)
    }
}
impl MutableMessages for [Message] {
    fn matching_mut(
        &mut self,
        predicate: fn(&Message) -> bool,
    ) -> impl Iterator<Item = (usize, &mut Message)> {
        self.iter_mut()
            .enumerate()
            .filter(move |(_, message)| predicate(message))
    }
}
impl MutableMessages for Vec<Message> {
    fn matching_mut(
        &mut self,
        predicate: fn(&Message) -> bool,
    ) -> impl Iterator<Item = (usize, &mut Message)> {
        self.as_mut_slice().matching_mut(predicate)
    }
}
impl<const N: usize> MutableMessages for [Message; N] {
    fn matching_mut(
        &mut self,
        predicate: fn(&Message) -> bool,
    ) -> impl Iterator<Item = (usize, &mut Message)> {
        self.as_mut_slice().matching_mut(predicate)
    }
}
fn pending_interaction_message(message: &Message) -> bool {
    matches!(
        message,
        Message::Approval {
            decision: ApprovalDecision::Pending,
            ..
        } | Message::UserInputRequest {
            state: InteractionRequestState::Pending,
            ..
        } | Message::McpElicitationRequest {
            state: InteractionRequestState::Pending,
            ..
        } | Message::CodexAppRequest {
            state: InteractionRequestState::Pending,
            ..
        }
    )
}

/// Expires pending interaction messages.
pub(crate) fn expire_pending_interaction_messages<C: MutableMessages + ?Sized>(
    messages: &mut C,
) -> usize {
    let mut count = 0;
    for (_, message) in messages.matching_mut(pending_interaction_message) {
        match message {
            Message::Approval { decision, .. } => {
                if *decision == ApprovalDecision::Pending {
                    *decision = ApprovalDecision::Interrupted;
                    count += 1;
                }
            }
            Message::UserInputRequest { state, .. } => {
                if *state == InteractionRequestState::Pending {
                    *state = InteractionRequestState::Interrupted;
                    count += 1;
                }
            }
            Message::McpElicitationRequest { state, .. } => {
                if *state == InteractionRequestState::Pending {
                    *state = InteractionRequestState::Interrupted;
                    count += 1;
                }
            }
            Message::CodexAppRequest { state, .. } => {
                if *state == InteractionRequestState::Pending {
                    *state = InteractionRequestState::Interrupted;
                    count += 1;
                }
            }
            _ => {}
        }
    }
    count
}

/// Cancels pending interaction messages.
pub(crate) fn cancel_pending_interaction_messages<C: MutableMessages + ?Sized>(
    messages: &mut C,
) -> Vec<usize> {
    let mut changed_indices = Vec::new();
    for (index, message) in messages.matching_mut(pending_interaction_message) {
        match message {
            Message::Approval { decision, .. } => {
                if *decision == ApprovalDecision::Pending {
                    *decision = ApprovalDecision::Rejected;
                    changed_indices.push(index);
                }
            }
            Message::UserInputRequest { state, .. } => {
                if *state == InteractionRequestState::Pending {
                    *state = InteractionRequestState::Canceled;
                    changed_indices.push(index);
                }
            }
            Message::McpElicitationRequest { state, .. } => {
                if *state == InteractionRequestState::Pending {
                    *state = InteractionRequestState::Canceled;
                    changed_indices.push(index);
                }
            }
            Message::CodexAppRequest { state, .. } => {
                if *state == InteractionRequestState::Pending {
                    *state = InteractionRequestState::Canceled;
                    changed_indices.push(index);
                }
            }
            _ => {}
        }
    }
    changed_indices
}

pub(crate) struct MessageUpdatedDeltaParts {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    pub(crate) message_index: usize,
    pub(crate) message_count: u32,
    pub(crate) message: Message,
    pub(crate) preview: String,
    pub(crate) status: SessionStatus,
    pub(crate) session_mutation_stamp: u64,
    pub(crate) session_seq: u64,
}

pub(crate) struct MessageCreatedDeltaParts {
    pub(crate) session_id: String,
    pub(crate) message_id: String,
    pub(crate) message_index: usize,
    pub(crate) message_count: u32,
    pub(crate) message: Message,
    pub(crate) preview: String,
    pub(crate) status: SessionStatus,
    pub(crate) session_queue: Option<SessionQueueDelta>,
    pub(crate) session_mutation_stamp: u64,
    pub(crate) session_seq: u64,
}

pub(crate) fn message_updated_delta_parts_for_indices(
    record: &mut SessionRecord,
    message_indices: Vec<usize>,
) -> Vec<MessageUpdatedDeltaParts> {
    let session_id = record.session.id.clone();
    let message_count = session_message_count(record);
    let preview = record.session.preview.clone();
    let status = record.session.status;
    let session_mutation_stamp = record.mutation_stamp;
    message_indices
        .into_iter()
        .filter_map(|message_index| {
            let message = record.session.messages.get(message_index)?.clone();
            let session_seq = record.next_body_delta_seq(message.id());
            Some(MessageUpdatedDeltaParts {
                session_id: session_id.clone(),
                message_id: message.id().to_owned(),
                message_index: global_message_index(record, message_index),
                message_count,
                message,
                preview: preview.clone(),
                status,
                session_mutation_stamp,
                session_seq,
            })
        })
        .collect()
}

pub(crate) fn message_created_delta_parts_for_indices(
    record: &mut SessionRecord,
    message_indices: Vec<usize>,
) -> Vec<MessageCreatedDeltaParts> {
    let session_id = record.session.id.clone();
    let created_count = message_indices.len();
    let indices_fit = created_count <= record.session.messages.len();
    debug_assert!(
        indices_fit,
        "created-message delta indices cannot exceed the transcript length"
    );
    // Contract: callers pass exactly the newly appended message suffix, in
    // append order. The progressive message counts below rely on that shape.
    let first_created_index = record.session.messages.len().saturating_sub(created_count);
    let is_created_suffix = message_indices
        .iter()
        .copied()
        .eq(first_created_index..record.session.messages.len());
    debug_assert!(
        is_created_suffix,
        "created-message delta indices must be the newly appended suffix in append order"
    );
    if !indices_fit || !is_created_suffix {
        return Vec::new();
    }
    let final_message_count = session_message_count(record);
    let initial_message_count = final_message_count.saturating_sub(created_count as u32);
    let preview = record.session.preview.clone();
    let status = record.session.status;
    let session_mutation_stamp = record.mutation_stamp;
    message_indices
        .into_iter()
        .enumerate()
        .filter_map(|(created_offset, message_index)| {
            // Release-mode safeguard; debug assertions above prove this is
            // `Some` for every current caller's same-lock created suffix.
            let message = record.session.messages.get(message_index)?.clone();
            let session_seq = record.next_body_delta_seq(message.id());
            Some(MessageCreatedDeltaParts {
                session_id: session_id.clone(),
                message_id: message.id().to_owned(),
                message_index: global_message_index(record, message_index),
                message_count: initial_message_count + created_offset as u32 + 1,
                message,
                preview: preview.clone(),
                status,
                session_queue: None,
                session_mutation_stamp,
                session_seq,
            })
        })
        .collect()
}

impl AppState {
    pub(crate) fn publish_message_created_delta_parts(
        &self,
        inner: &StateInner,
        revision: u64,
        creates: Vec<MessageCreatedDeltaParts>,
    ) {
        for created in creates {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageCreated {
                    revision,
                    session_id: created.session_id,
                    message_id: created.message_id,
                    message_index: created.message_index,
                    message_count: created.message_count,
                    message: created.message,
                    preview: created.preview,
                    status: created.status,
                    session_queue: created.session_queue,
                    session_mutation_stamp: Some(created.session_mutation_stamp),
                    session_seq: Some(created.session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            );
        }
    }

    pub(crate) fn publish_message_updated_delta_parts(
        &self,
        inner: &StateInner,
        revision: u64,
        updates: Vec<MessageUpdatedDeltaParts>,
    ) {
        for update in updates {
            self.publish_delta_locked(
                &inner,
                DeltaEvent::MessageUpdated {
                    revision,
                    session_id: update.session_id,
                    message_id: update.message_id,
                    message_index: update.message_index,
                    message_count: update.message_count,
                    message: update.message,
                    preview: update.preview,
                    status: update.status,
                    session_mutation_stamp: Some(update.session_mutation_stamp),
                    session_seq: Some(update.session_seq),
                    body_seq_epoch: Some(self.server_instance_id.clone()),
                },
            );
        }
    }
}

/// Marks running command messages as failed.
pub(crate) fn fail_running_command_messages<C: MutableMessages + ?Sized>(messages: &mut C) {
    for (_, message) in messages.matching_mut(|message| {
        matches!(
            message,
            Message::Command {
                status: CommandStatus::Running,
                ..
            }
        )
    }) {
        if let Message::Command { status, .. } = message {
            if *status == CommandStatus::Running {
                *status = CommandStatus::Error;
            }
        }
    }
}

/// Builds message positions.
pub(crate) fn build_message_positions<'a>(
    messages: impl IntoIterator<Item = &'a Message>,
) -> HashMap<String, usize> {
    messages
        .into_iter()
        .enumerate()
        .map(|(index, message)| (message.id().to_owned(), index))
        .collect()
}

pub(crate) fn message_index_on_record(
    record: &mut SessionRecord,
    message_id: &str,
) -> Option<usize> {
    if let Some(index) = record.message_positions.get(message_id).copied() {
        if record
            .session
            .messages
            .get(index)
            .is_some_and(|message| message.id() == message_id)
        {
            return Some(index);
        }
    }

    record.message_positions = build_message_positions(&record.session.messages);
    record.message_positions.get(message_id).copied()
}

// A fresh prompt is expected to miss. Unlike the repairing lookup, this
// membership check never rebuilds the transcript index on that normal path.
pub(crate) fn cached_message_index_on_record(
    record: &SessionRecord,
    message_id: &str,
) -> Option<usize> {
    record
        .message_positions
        .get(message_id)
        .copied()
        .filter(|index| {
            record
                .session
                .messages
                .get(*index)
                .is_some_and(|message| message.id() == message_id)
        })
}

pub(crate) fn insert_message_on_record(
    record: &mut SessionRecord,
    index: usize,
    message: Message,
) -> usize {
    record.mark_body_changed(message.id());
    let index = index.min(record.session.messages.len());
    let prompt = message.user_prompt_text().map(str::to_owned);
    let appended = index == record.session.messages.len();
    record.resident_message_bytes.sync(&record.session.messages);
    let inserted_bytes = message.resident_bytes();
    record.session.messages.insert(index, message);
    record.transcript_fully_cold = false;
    record.resident_message_bytes.record_insert(
        index,
        inserted_bytes,
        record.session.messages.stamp(),
    );
    record.message_positions = build_message_positions(&record.session.messages);
    sync_retained_transcript_metadata(record);
    if let Some(prompt) = prompt {
        if appended {
            append_prompt_history(record, &prompt);
        } else if record.session.messages_loaded {
            set_prompt_history_on_record(
                record,
                prompt_history_from_messages(&record.session.messages),
            );
        } else {
            // A partial resident window cannot establish the canonical prompt
            // order. Preserve the separately hydrated/persisted history until
            // a complete transcript replacement can rebuild it authoritatively.
        }
    }
    index
}

/// Pushes message on record.
pub(crate) fn push_message_on_record(record: &mut SessionRecord, mut message: Message) -> usize {
    if let Message::EngramControl { card, .. } = &mut message
        && let Some(cause) = &mut card.causal_failure
    {
        cause.publication_pending = true;
    }
    insert_message_on_record(record, record.session.messages.len(), message)
}

/// Keeps a short post-turn window for watcher events that arrive after completion.
pub(crate) fn finish_active_turn_file_change_tracking(record: &mut SessionRecord) {
    record.active_turn_mailbox_notification = None;
    if record.active_turn_start_message_count.take().is_some() {
        record.active_turn_file_change_grace_deadline =
            Some(std::time::Instant::now() + ACTIVE_TURN_FILE_CHANGE_GRACE);
        if let Some(tracking) = &record.file_change_tracking {
            tracking
                .publication
                .lock()
                .expect("file tracking mutex poisoned")
                .completed = true;
        }
        return;
    }

    record.active_turn_file_changes.clear();
    record.active_turn_file_change_grace_deadline = None;
    record.file_change_tracking = None;
}

/// Clears active turn file-change tracking without opening the post-turn grace window.
///
/// Used by normal non-turn-completion cleanup paths (`session::interaction`,
/// `state_accessors`) and by persist-failure rollback paths
/// (`session::lifecycle`, `turn_lifecycle`). Keep this as an unconditional wipe:
/// callers use it when any pending watcher summary/grace deadline would be
/// misleading, either because no completed turn should be summarized or because
/// a failed persistence step rolled back the terminal message that would have
/// owned the summary.
pub(crate) fn clear_active_turn_file_change_tracking(record: &mut SessionRecord) {
    record.file_change_tracking = None;
    record.active_turn_mailbox_notification = None;
    record.active_turn_start_message_count = None;
    record.active_turn_file_changes.clear();
    record.active_turn_file_change_grace_deadline = None;
}

pub(crate) fn file_change_summary_title(
    tracking: &Option<Arc<FileChangeTrackingLifetime>>,
    files: &[FileChangeSummaryEntry],
) -> String {
    let (observed, bounded) = tracking
        .as_ref()
        .map(|tracking| {
            let publication = tracking
                .publication
                .lock()
                .expect("file tracking mutex poisoned");
            (publication.observed_changes, publication.bounded)
        })
        .unwrap_or((files.len(), false));
    if bounded {
        format!(
            "{observed} workspace change notifications during turn (bounded sample and directory markers)"
        )
    } else if files
        .iter()
        .any(|file| file.kind == WorkspaceFileChangeKind::Subtree)
    {
        "Workspace changes during turn (includes directory markers)".to_owned()
    } else if files.len() == 1 {
        "1 file changed during turn".to_owned()
    } else {
        format!("{} files changed during turn", files.len())
    }
}

/// Pushes the active turn file-change summary on record.
pub(crate) fn push_active_turn_file_changes_on_record(
    record: &mut SessionRecord,
    message_id: String,
) -> bool {
    if record.active_turn_file_changes.is_empty() {
        return false;
    }

    let files = std::mem::take(&mut record.active_turn_file_changes)
        .into_iter()
        .map(|(path, kind)| FileChangeSummaryEntry { path, kind })
        .collect::<Vec<_>>();
    if record.active_turn_start_message_count.is_none()
        && let Some(tracking) = &record.file_change_tracking
    {
        tracking
            .publication
            .lock()
            .expect("file tracking mutex poisoned")
            .late_summary_id = Some(message_id.clone());
    }
    let title = file_change_summary_title(&record.file_change_tracking, &files);
    if record.active_turn_start_message_count.is_some()
        && let Some(tracking) = &record.file_change_tracking
    {
        // The first late card has its own notifications and bounding state.
        // Subsequent captures may amend that card without recounting this one.
        let mut publication = tracking
            .publication
            .lock()
            .expect("file tracking mutex poisoned");
        publication.observed_changes = 0;
        publication.bounded = false;
    }
    push_message_on_record(
        record,
        Message::FileChanges {
            id: message_id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            title,
            files,
        },
    );
    true
}

/// Pushes session markdown note on record.
pub(crate) fn push_session_markdown_note_on_record(
    record: &mut SessionRecord,
    message_id: String,
    title: &str,
    markdown: String,
) {
    let message = Message::Markdown {
        id: message_id,
        timestamp: stamp_now(),
        author: Author::Assistant,
        title: title.to_owned(),
        markdown,
    };
    if let Some(preview) = message.preview_text() {
        record.session.preview = preview;
    }
    push_message_on_record(record, message);
}

/// Replaces session messages on record.
pub(crate) fn replace_session_messages_on_record(
    record: &mut SessionRecord,
    messages: Vec<Message>,
    fallback_preview: Option<String>,
) {
    if record.is_local_session() {
        record.body_sequence.replacement_pending = true;
        record.body_sequence.unrepresented_messages.clear();
    }
    record.body_sequence.replacement_generation =
        record.body_sequence.replacement_generation.wrapping_add(1);
    record.message_start_index = 0;
    record.session.messages = messages.into();
    record.transcript_fully_cold = false;
    record.resident_message_bytes = ResidentMessageBytes::from_messages(&record.session.messages);
    set_prompt_history_on_record(
        record,
        prompt_history_from_messages(&record.session.messages),
    );
    record.message_positions = build_message_positions(&record.session.messages);
    sync_retained_transcript_metadata(record);
    record.session.preview = record
        .session
        .messages
        .iter()
        .rev()
        .find_map(Message::preview_text)
        .or(fallback_preview)
        .unwrap_or_else(|| "Ready for a prompt.".to_owned());
}

/// Handles Codex thread messages from JSON.
pub(crate) fn codex_thread_messages_from_json(
    inner: &mut StateInner,
    thread: &Value,
) -> Option<Vec<Message>> {
    let turns = thread.get("turns").and_then(Value::as_array)?;
    let mut messages = Vec::new();
    for turn in turns {
        append_codex_thread_turn_messages(inner, turn, &mut messages)?;
    }
    (!messages.is_empty()).then_some(messages)
}

/// Appends Codex thread turn messages.
fn append_codex_thread_turn_messages(
    inner: &mut StateInner,
    turn: &Value,
    messages: &mut Vec<Message>,
) -> Option<()> {
    let items = turn.get("items").and_then(Value::as_array)?;
    for item in items {
        append_codex_thread_item_messages(inner, item, messages);
    }
    if let Some(text) = codex_thread_turn_status_text(turn) {
        messages.push(Message::Text {
            attachments: Vec::new(),
            id: inner.next_message_id(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text,
            expanded_text: None,
            source: None,
        });
    }
    Some(())
}

/// Appends Codex thread item messages.
fn append_codex_thread_item_messages(
    inner: &mut StateInner,
    item: &Value,
    messages: &mut Vec<Message>,
) {
    match item.get("type").and_then(Value::as_str) {
        Some("userMessage") => {
            if let Some(text) = codex_thread_user_message_text(item) {
                messages.push(Message::Text {
                    attachments: Vec::new(),
                    id: inner.next_message_id(),
                    timestamp: stamp_now(),
                    author: Author::You,
                    text,
                    expanded_text: None,
                    source: None,
                });
            }
        }
        Some("agentMessage") => {
            let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return;
            };
            messages.push(Message::Text {
                attachments: Vec::new(),
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: text.to_owned(),
                expanded_text: None,
                source: None,
            });
        }
        Some("reasoning") => {
            let lines = codex_thread_reasoning_lines(item);
            if lines.is_empty() {
                return;
            }
            messages.push(Message::Thinking {
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Codex reasoning".to_owned(),
                lines,
            });
        }
        Some("plan") => {
            let Some(text) = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return;
            };
            messages.push(Message::Markdown {
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Codex plan".to_owned(),
                markdown: text.to_owned(),
            });
        }
        Some("commandExecution") => {
            let Some(command) = item
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return;
            };
            messages.push(Message::Command {
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                command: command.to_owned(),
                command_language: Some(shell_language().to_owned()),
                output: item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                output_language: infer_command_output_language(command).map(str::to_owned),
                status: codex_thread_command_status(item),
            });
        }
        Some("fileChange") => {
            let Some(changes) = item.get("changes").and_then(Value::as_array) else {
                return;
            };
            if item.get("status").and_then(Value::as_str) != Some("completed") {
                return;
            }
            for change in changes {
                let Some(file_path) = change
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let diff = change.get("diff").and_then(Value::as_str).unwrap_or("");
                if diff.trim().is_empty() {
                    continue;
                }
                let change_type = match change.pointer("/kind/type").and_then(Value::as_str) {
                    Some("add") => ChangeType::Create,
                    _ => ChangeType::Edit,
                };
                let summary = match change_type {
                    ChangeType::Create => format!("Created {}", short_file_name(file_path)),
                    ChangeType::Edit => format!("Updated {}", short_file_name(file_path)),
                };
                let message_id = inner.next_message_id();
                messages.push(Message::Diff {
                    id: message_id.clone(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    change_set_id: Some(diff_change_set_id(&message_id)),
                    file_path: file_path.to_owned(),
                    summary,
                    diff: diff.to_owned(),
                    language: Some("diff".to_owned()),
                    change_type,
                });
            }
        }
        Some(item_type) => {
            let Some(markdown) = codex_thread_fallback_markdown(item, item_type) else {
                return;
            };
            messages.push(Message::Markdown {
                id: inner.next_message_id(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: codex_thread_fallback_title(item_type),
                markdown,
            });
        }
        None => {}
    }
}

/// Handles Codex thread user message text.
fn codex_thread_user_message_text(item: &Value) -> Option<String> {
    let content = item.get("content").and_then(Value::as_array)?;
    let parts: Vec<String> = content
        .iter()
        .filter_map(codex_thread_user_input_text)
        .collect();
    let joined = parts.join("\n\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Handles Codex thread user input text.
fn codex_thread_user_input_text(input: &Value) -> Option<String> {
    match input.get("type").and_then(Value::as_str) {
        Some("text") => input
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        Some("image") => input
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| format!("Image: {value}")),
        Some("localImage") => input
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| format!("Local image: {value}")),
        Some("skill") => codex_thread_named_path_text(input, "Skill"),
        Some("mention") => codex_thread_named_path_text(input, "Mention"),
        _ => None,
    }
}

/// Handles Codex thread named path text.
fn codex_thread_named_path_text(input: &Value, label: &str) -> Option<String> {
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let path = input
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (name, path) {
        (Some(name), Some(path)) => Some(format!("{label}: {name} ({path})")),
        (Some(name), None) => Some(format!("{label}: {name}")),
        (None, Some(path)) => Some(format!("{label}: {path}")),
        (None, None) => None,
    }
}

/// Handles Codex thread reasoning lines.
fn codex_thread_reasoning_lines(item: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for key in ["summary", "content"] {
        let Some(values) = item.get(key).and_then(Value::as_array) else {
            continue;
        };
        for value in values {
            let Some(text) = value.as_str() else {
                continue;
            };
            for line in text.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_owned());
                }
            }
        }
    }
    lines
}

/// Handles Codex thread command status.
fn codex_thread_command_status(item: &Value) -> CommandStatus {
    match item.get("status").and_then(Value::as_str) {
        Some("completed") => match item.get("exitCode").and_then(Value::as_i64) {
            Some(0) | None => CommandStatus::Success,
            Some(_) => CommandStatus::Error,
        },
        Some("failed") | Some("declined") => CommandStatus::Error,
        _ => CommandStatus::Running,
    }
}

/// Handles Codex thread turn status text.
fn codex_thread_turn_status_text(turn: &Value) -> Option<String> {
    match turn.get("status").and_then(Value::as_str) {
        Some("failed") => {
            let detail = turn
                .get("error")
                .filter(|value| !value.is_null())
                .map(summarize_error)
                .unwrap_or_else(|| "Codex reported a turn failure.".to_owned());
            Some(format!("Turn failed: {detail}"))
        }
        Some("interrupted") => Some("Turn interrupted.".to_owned()),
        _ => None,
    }
}

/// Handles Codex thread fallback title.
fn codex_thread_fallback_title(item_type: &str) -> String {
    match item_type {
        "mcpToolCall" => "Codex MCP tool call".to_owned(),
        "dynamicToolCall" => "Codex dynamic tool call".to_owned(),
        _ => format!("Codex {item_type}"),
    }
}

/// Handles Codex thread fallback markdown.
fn codex_thread_fallback_markdown(item: &Value, item_type: &str) -> Option<String> {
    let mut sections = vec![format!("Codex returned a `{item_type}` thread item.")];
    if let Some(tool) = item
        .get("tool")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sections.push(format!("Tool: `{tool}`"));
    }
    if let Some(server) = item
        .get("server")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sections.push(format!("Server: `{server}`"));
    }
    if let Some(status) = item
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sections.push(format!("Status: `{status}`"));
    }
    if let Some(prompt) = item
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        sections.push(prompt.to_owned());
    }
    if let Some(error) = item.get("error").filter(|value| !value.is_null()) {
        sections.push(format!("Error: {}", summarize_error(error)));
    }
    Some(sections.join("\n\n"))
}
