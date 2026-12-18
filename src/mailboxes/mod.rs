/*
Durable neutral mailbox storage.

Mailboxes are coordination records, not agent sessions: they have no runtime,
workdir, prompt queue, or model. SQLite is authoritative for message bodies and
participant cursors and issued read-page receipts. Reads record issuance but
never acknowledgement; both receipt and legacy numeric acknowledgements verify
issuance before advancing. This store owns one long-lived connection, independent of
the ordinary AppState persist worker, so mailbox append/read/ack remains usable
after that worker shuts down.
*/

// This file is the module's parent. It keeps the limits, the message,
// request and error types, the store's struct and its guards. The session
// side, the HTTP handlers and the store's operations live in child modules,
// split from the former single mailboxes.rs. Five more children were files
// beside it, named mailbox_*.rs: append_wake (the local wake after an
// append), acknowledged_wake (a wake kept across its acknowledgement),
// continuation_coverage (proofs that a continuation is fulfilled),
// current_status (the exact read's status projection) and status_text (its
// wording). The cfg(test) imports below are what the store tests
// (tests.rs, `use super::*`) take from this file's scope.

use crate::federation::executor::FederationExecutorReservationCache;
use crate::federation::mailbox::{
    FederationMailboxClientRead, FederationMailboxReadCache, NativeMailboxRouteMiss,
};
use crate::mailbox_relay::{
    MailboxRelayDrainOwner, MailboxRelayHomeRpcFailures, MailboxRelayHomeWakeRefusals,
};
use crate::mailbox_test_request::{MailboxTestPayload, MailboxTestSenderScope};
use crate::mailboxes::current_status::MailboxMessageCurrentStatus;
use crate::persist::SqliteStateWriterAdmission;
#[cfg(test)]
use crate::persist::{
    lock_sqlite_state_writer, lock_sqlite_state_writer_for, sqlite_state_write_lock,
};
use crate::prompt_queue::QueuedTurnOwner;
#[cfg(test)]
use crate::wire::ApiError;
use crate::wire::MessageSource;
#[cfg(test)]
use anyhow::{anyhow, bail};
#[cfg(test)]
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

mod acknowledged_wake;
mod api;
mod append_wake;
mod continuation_coverage;
mod current_status;
mod send;
mod status_text;
mod store_admission;
mod store_append;
mod store_delivery;
mod store_participants;
mod store_read;
mod store_rows;
mod store_wakeups;
mod wake_queue;
mod wake_recovery;

// What the rest of termal uses from the child modules.
pub(crate) use self::acknowledged_wake::{
    MailboxWakeBoundary, rewrite_queued_wake_as_continuation,
};
pub(crate) use self::api::{
    acknowledge_mailbox, list_mailboxes_api, mailbox_api_error, mailbox_id_echo, read_mailbox,
    read_mailbox_message, send_mailbox_message, submit_delegation_review_result,
};
pub(crate) use self::continuation_coverage::{
    MailboxContinuationCoverage, note_mailbox_continuation_boundary,
};
pub(crate) use self::current_status::{
    attach_mailbox_message_current_status, mailbox_current_status_unavailable,
};
pub(crate) use self::status_text::{
    mailbox_current_status_summary_with_cause, mailbox_relay_current_status_summary,
};
pub(crate) use self::store_read::max_occupied_delegation_review_submission_attempt_on;
pub(crate) use self::store_rows::{
    begin_mailbox_write, mailbox_message_for_idempotency_key, mailbox_message_from_row,
    mailbox_participant_key, mailbox_participant_retired_during_read, mailbox_processed_through,
    mailbox_summaries_for_session_with_empty, require_mailbox_read_participant,
    upsert_mailbox_participant, validate_mailbox_append_input,
};
pub(crate) use self::wake_queue::mailbox_notification_text;

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::store_read::DELEGATION_REVIEW_RESULT_KEYS_BY_CHILD_SQL;
#[cfg(test)]
pub(crate) use self::{api::*, continuation_coverage::*, status_text::*, store_rows::*};

pub(crate) const MAX_MAILBOX_BODY_BYTES: usize = 256 * 1024;
pub(crate) const MAX_MAILBOX_METADATA_BYTES: usize = 4 * 1024;
pub(crate) const MAILBOX_WRITER_ADMISSION_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(test)]
std::thread_local! {
    pub(crate) static TEST_MAILBOX_AFTER_PREFIX_OBSERVATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxParticipant {
    pub(crate) session_id: String,
    pub(crate) display_name: String,
    pub(crate) processed_through: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) left_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxSummary {
    pub(crate) id: String,
    pub(crate) participants: Vec<MailboxParticipant>,
    pub(crate) latest_sequence: u64,
    pub(crate) unread_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) latest_message_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) latest_message_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) test_request: Option<MailboxTestPayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) notification_cause: Option<String>,
    pub(crate) id: String,
    pub(crate) mailbox_id: String,
    pub(crate) sequence: u64,
    pub(crate) sender_session_id: String,
    pub(crate) sender_name: String,
    pub(crate) target_session_id: String,
    pub(crate) target_name: String,
    pub(crate) created_at: String,
    pub(crate) class: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state_stamp: Option<String>,
    pub(crate) body: String,
    #[serde(default, skip_serializing)]
    pub(crate) idempotency_key: String,
    #[serde(default, skip_serializing)]
    pub(crate) unread_depth_at_append: u64,
    pub(crate) notification_state: String,
    /// Usually the shared sentence for `notification_state`
    /// (`mailbox_wake_state_sentence`). Remote-target domain exact reads
    /// instead use their existing `notification_cause`; the state remains
    /// the stored disposition. Page and local-target reads keep the state sentence.
    /// Empty from mailbox homes that predate it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) notification_summary: String,
    /// The exact-message read's current projection
    /// (`attach_mailbox_message_current_status`); absent on page reads and
    /// from mailbox homes that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) current_status: Option<MailboxMessageCurrentStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailboxAppendInput {
    pub(crate) sender_session_id: String,
    pub(crate) sender_name: String,
    pub(crate) target_session_id: String,
    pub(crate) target_name: String,
    pub(crate) body: String,
    pub(crate) idempotency_key: String,
    pub(crate) topic: Option<String>,
    pub(crate) state_stamp: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailboxIdempotencyRecord {
    pub(crate) test_request: Option<MailboxTestPayload>,
    test_request_scope: Option<MailboxTestSenderScope>,
    pub(crate) sender_session_id: String,
    pub(crate) idempotency_key: String,
    pub(crate) mailbox_id: String,
    pub(crate) message_id: String,
    pub(crate) sequence: u64,
    pub(crate) sender_name: String,
    pub(crate) target_session_id: String,
    pub(crate) target_name: String,
    pub(crate) body: String,
    pub(crate) topic: Option<String>,
    pub(crate) state_stamp: Option<String>,
    pub(crate) unread_depth_at_append: u64,
    pub(crate) dispatch_outcome: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxAppendReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) notification_cause: Option<String>,
    pub(crate) mailbox_id: String,
    pub(crate) message_id: String,
    pub(crate) sequence: u64,
    pub(crate) unread_depth: u64,
    pub(crate) notification_disposition: String,
    pub(crate) duplicate: bool,
    pub(crate) sender_processed_through: u64,
    pub(crate) sender_cursor_advanced: bool,
    /// The receipt's plain-language line (`mailbox_send_receipt_note`), set
    /// where the API returns the receipt, after any id rewriting, so it names
    /// the id the caller holds. Never stored with the receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) receipt_note: Option<String>,
}

impl MailboxAppendReceipt {
    /// This receipt with its line, written for the id it carries now.
    pub(crate) fn with_receipt_note(mut self) -> Self {
        self.receipt_note = Some(status_text::mailbox_send_receipt_note(
            &self.notification_disposition,
            &self.message_id,
            self.duplicate,
        ));
        self
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MailboxReadResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) receipt_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) read_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) page_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cursor_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reader_session_id: Option<String>,
    pub(crate) messages: Vec<MailboxMessage>,
    pub(crate) after_sequence: u64,
    pub(crate) processed_through: u64,
    #[serde(default)]
    pub(crate) receipt: Option<String>,
    #[serde(default)]
    pub(crate) has_more: bool,
    #[serde(default)]
    pub(crate) next_after_sequence: Option<u64>,
}

pub(crate) struct MailboxAppendResult {
    pub(crate) receipt: MailboxAppendReceipt,
    pub(crate) finalization: Option<MailboxDispatchFinalizationGuard>,
}

impl std::fmt::Debug for MailboxAppendResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MailboxAppendResult")
            .field("receipt", &self.receipt)
            .field("requires_finalization", &self.finalization.is_some())
            .finish()
    }
}

impl std::ops::Deref for MailboxAppendResult {
    type Target = MailboxAppendReceipt;

    fn deref(&self) -> &Self::Target {
        &self.receipt
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MailboxDispatchOutcomeRecord {
    Recorded { state_advanced: bool },
    AlreadyFinalized { dispatch_outcome: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailboxUnreadWakeup {
    pub(crate) mailbox_id: String,
    pub(crate) message_id: String,
    pub(crate) sequence: u64,
    pub(crate) unread_count: u64,
    pub(crate) sender_session_id: String,
    pub(crate) sender_name: String,
    pub(crate) topic: Option<String>,
    pub(crate) typed_test_request: bool,
}

/// The queue head as dispatch-time revalidation saw it under the state lock.
#[derive(Clone, Debug)]
pub(crate) struct FrontMailboxHead {
    pub(crate) typed: bool,
    pub(crate) prompt_id: String,
    pub(crate) mailbox_id: String,
    pub(crate) message_id: String,
    pub(crate) sequence: u64,
    pub(crate) text: String,
    pub(crate) source: Option<MessageSource>,
}

/// One optimistic revalidation read: the head snapshot plus what the mailbox
/// store said about it off the state lock.
#[derive(Clone, Debug)]
pub(crate) struct FrontMailboxRevalidation {
    pub(crate) head: FrontMailboxHead,
    pub(crate) wakeup: Option<MailboxUnreadWakeup>,
    pub(crate) boundary: Option<MailboxWakeBoundary>,
}

#[derive(Default)]
pub(crate) struct MailboxWakeQueueOutcome {
    pub(crate) accepted: bool,
    pub(crate) changed: bool,
    pub(crate) relay_owner: Option<MailboxRelayDrainOwner>,
    pub(crate) local_head_owner: Option<QueuedTurnOwner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MailboxWakeupRecovery {
    NeverWoken,
    AllUnreadAfterBoot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MailboxStoreErrorKind {
    Validation,
    Conflict,
    NotFound,
    ParticipantRetiredDuringRead,
    Retryable,
    Capacity,
}

#[derive(Debug)]
pub(crate) struct MailboxStoreError {
    pub(crate) kind: MailboxStoreErrorKind,
    pub(crate) message: String,
    // Only a lead writer-admission refusal may certify notCommitted. An
    // operation with an earlier commit must never reuse that certificate.
    writer_admission: bool,
}

impl std::fmt::Display for MailboxStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for MailboxStoreError {}

pub(crate) fn mailbox_store_error(
    kind: MailboxStoreErrorKind,
    message: impl Into<String>,
) -> anyhow::Error {
    MailboxStoreError {
        kind,
        message: message.into(),
        writer_admission: false,
    }
    .into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendMailboxMessageRequest {
    pub(crate) target_session_id: String,
    pub(crate) message: String,
    pub(crate) idempotency_key: String,
    #[serde(default)]
    pub(crate) topic: Option<String>,
    #[serde(default)]
    pub(crate) state_stamp: Option<String>,
    #[serde(default)]
    pub(crate) class: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadMailboxRequest {
    #[serde(default)]
    pub(crate) read_key: Option<String>,
    // Only the agent MCP/CLI transport opts into durable page issuance.
    // Missing stays preview-safe for existing UI bundles and old bridges.
    #[serde(default)]
    pub(crate) issue_receipt: bool,
    #[serde(default)]
    pub(crate) after_sequence: Option<u64>,
    #[serde(default = "default_mailbox_read_limit")]
    pub(crate) limit: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AcknowledgeMailboxRequest {
    pub(crate) receipt: Option<String>,
    pub(crate) expected_processed_through: Option<u64>,
    pub(crate) processed_through: Option<u64>,
    #[serde(default)]
    pub(crate) no_continuation: bool,
}

fn default_mailbox_read_limit() -> u64 {
    50
}

#[derive(Default)]
struct MailboxDispatchFinalizationState {
    pending_message_ids: HashSet<String>,
    #[cfg(test)]
    waiters_by_message_id: HashMap<String, usize>,
}

#[derive(Default)]
struct MailboxDispatchFinalization {
    state: Mutex<MailboxDispatchFinalizationState>,
    changed: Condvar,
}

pub(crate) struct MailboxStore {
    pub(crate) path: PathBuf,
    pub(crate) coordination_store_id: Option<String>,
    pub(crate) native_route_misses: Mutex<VecDeque<NativeMailboxRouteMiss>>,
    pub(crate) federation_reads: Mutex<FederationMailboxReadCache>,
    pub(crate) federation_read_intents: Mutex<HashMap<String, FederationMailboxClientRead>>,
    /// Invalidates optimistic zero-unread coverage reads on a new append.
    pub(crate) continuation_epoch: AtomicU64,
    pub(crate) connection: Mutex<Option<rusqlite::Connection>>,
    pub(crate) write_lock: Arc<SqliteStateWriterAdmission>,
    pub(crate) write_admission_timeout: Duration,
    dispatch_finalization: Arc<MailboxDispatchFinalization>,
    /// Serializes the durable structured-review append with recovery's
    /// read/probe decision. The main AppState mutex is never held across this
    /// coordination-store I/O; a conditional attempt check protects the later
    /// in-memory probe commit from a concurrent delegation rearm.
    pub(crate) delegation_review_recovery_guard: Mutex<()>,
    /// Monotonic counter incremented under `delegation_review_recovery_guard`
    /// after each `append_delegation_review_result` attempt so negative
    /// recovery probes cached at an older generation never suppress reading a
    /// structured review envelope appended later in the same process.
    delegation_review_result_generation: AtomicU64,
    pub(crate) executor_reservations: Mutex<FederationExecutorReservationCache>,
    // Live admission evidence bridges primary queue exposure and a failed
    // coordination marker write. Not handoff authority or a boot tombstone.
    pub(crate) relay_live_queued: Mutex<HashSet<(String, String, u64)>>,
    /// Process-local refusals of home wake obligations, for diagnostics only.
    pub(crate) relay_home_wake_refusals: MailboxRelayHomeWakeRefusals,
    /// Bounded home-side 5xx metadata; cleared on restart, never persisted.
    pub(crate) relay_home_rpc_failures: MailboxRelayHomeRpcFailures,
    #[cfg(test)]
    pub(crate) before_native_wake: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(crate) before_relay_association_authorize: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(crate) before_relay_read_association: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(crate) before_review_result_generation_bump: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    pub(crate) before_review_recovery_probe_guard: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    internal_writer_waiters: Mutex<usize>,
    #[cfg(test)]
    internal_writer_waiter_changed: Condvar,
}

pub(crate) struct MailboxConnectionGuard<'a> {
    pub(crate) guard: std::sync::MutexGuard<'a, Option<rusqlite::Connection>>,
}

pub(crate) struct MailboxDispatchFinalizationGuard {
    dispatch_finalization: Arc<MailboxDispatchFinalization>,
    pub(crate) message_id: String,
}

#[cfg(test)]
fn decrement_dispatch_waiter(state: &mut MailboxDispatchFinalizationState, message_id: &str) {
    if let Some(waiters) = state.waiters_by_message_id.get_mut(message_id) {
        *waiters -= 1;
        if *waiters == 0 {
            state.waiters_by_message_id.remove(message_id);
        }
    }
}

impl Drop for MailboxDispatchFinalizationGuard {
    fn drop(&mut self) {
        // Panic-safe release: if dispatch unwinds after the durable append,
        // the NULL outcome remains the conservative durableButNotWoken
        // fallback and no same-process duplicate can stay parked forever.
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_message_ids.remove(&self.message_id);
        self.dispatch_finalization.changed.notify_all();
    }
}

impl std::ops::Deref for MailboxConnectionGuard<'_> {
    type Target = rusqlite::Connection;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_ref()
            .expect("enabled mailbox store should own a connection")
    }
}

impl std::ops::DerefMut for MailboxConnectionGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_mut()
            .expect("enabled mailbox store should own a connection")
    }
}

pub(crate) fn mailbox_preview(body: &str) -> String {
    const MAX_CHARS: usize = 160;
    // Normalize whitespace before dropping controls so line/tab boundaries still
    // separate words. Remove invisible direction/format marks from display only.
    let display_text: String = body
        .chars()
        .map(|character| {
            if character.is_whitespace() {
                ' '
            } else {
                character
            }
        })
        .filter(|character| {
            !character.is_control()
                && !matches!(
                    character,
                    '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2060}'..='\u{2064}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{feff}'
                )
        })
        .collect();
    let single_line = display_text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = single_line.chars();
    let preview = chars.by_ref().take(MAX_CHARS).collect::<String>();
    if chars.next().is_some() {
        format!("{preview}…")
    } else {
        preview
    }
}

#[cfg(test)]
mod tests;
