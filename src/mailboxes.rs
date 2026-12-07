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

use crate::api::{api_json_rejection, run_blocking_api};
#[cfg(test)]
use crate::coordination_persist::ensure_sqlite_coordination_schema_for_path;
use crate::delegation_review_results::{
    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN, reserved_delegation_review_message,
};
use crate::engram_control_mode::dispatch_queue_position;
use crate::engram_queued_admission::QueuedTurnOwner;
#[cfg(test)]
use crate::federation_delivery::federation_delivery_test_cut;
use crate::federation_delivery::{
    FederationDelivery, federation_delivery_check_central, federation_delivery_commit_central,
    federation_delivery_conflict,
};
use crate::federation_delivery_routes::SendMailboxApiRequest;
use crate::federation_executor_reservations::FederationExecutorReservationCache;
use crate::federation_identity::{FEDERATION_STALE_AUTHORITY, FederationPeerSnapshot};
use crate::federation_link::FederationLinkLease;
use crate::federation_mailbox_bridge::mailbox_reference_handle;
use crate::federation_mailbox_identity::federation_mailbox_participant_current_locked;
use crate::federation_mailbox_local_history::{NativeMailboxRouteMiss, OriginalMailboxLookup};
use crate::federation_mailbox_namespace::{
    NativeMailboxNamespace, native_sender_has_domain_intent, native_sender_has_relay_intent,
};
use crate::federation_mailbox_protocol::{
    FederationMailboxBinding, FederationMailboxOperation, federation_mailbox_root_locked,
};
use crate::federation_mailbox_reads::{FederationMailboxClientRead, FederationMailboxReadCache};
use crate::federation_snapshots::federation_snapshot_locked;
use crate::mailbox_acknowledged_wake::{
    MailboxWakeBoundary, mailbox_continuation_notification_text,
    rewrite_queued_wake_as_continuation,
};
use crate::mailbox_current_status::{
    MailboxMessageCurrentStatus, attach_mailbox_message_current_status,
    mailbox_current_status_unavailable,
};
use crate::mailbox_relay_dispatch::{
    MailboxRelayDrainOwner, local_mailbox_head_for_relay, mailbox_fifo_authority_is_fenced,
    mailbox_fifo_entry_is_runnable, mailbox_fifo_prefix, mailbox_fifo_protected_floor,
    mailbox_relay_admission_held, mailbox_relay_peer_current_locked, relay_wake_covers_boundary,
};
use crate::mailbox_relay_errors::MailboxRelayHomeRpcFailures;
use crate::mailbox_relay_protocol::{
    MailboxRelayAppend, MailboxRelayLocator, MailboxRelayPrincipal, same_mailbox_relay_enrollment,
};
use crate::mailbox_relay_routes::{
    MailboxRelayListing, MailboxRelayUnavailableDomain, MailboxUnavailablePriorDomain,
};
use crate::mailbox_relay_schema::mailbox_relay_store_id;
use crate::mailbox_relay_store::{
    check_mailbox_relay_home, commit_mailbox_relay_append, relay_store_error,
};
use crate::mailbox_relay_wakes::{MailboxRelayHomeWakeRefusals, MailboxRelayWakeSegment};
use crate::mailbox_status_text::{mailbox_send_receipt_note, mailbox_wake_state_sentence};
use crate::mailbox_test_request::{MailboxTestPayload, validate_mailbox_test_payload};
use crate::mailbox_test_request_custody::{
    MailboxTestSendCustody, MailboxTestSenderScope, mailbox_test_payload_from_row,
    mailbox_test_scope_from_row, validate_mailbox_test_sender_scope,
};
use crate::mailbox_test_request_pending::create_causal_pending;
use crate::output_encoding::Json;
#[cfg(test)]
use crate::persist::open_sqlite_state_connection;
use crate::persist::{
    SqliteStateWriterAdmission, SqliteStateWriterGuard, lock_sqlite_state_writer,
    lock_sqlite_state_writer_for, sqlite_state_write_lock,
};
use crate::queued_prompt_durability::{
    queued_head_held_for_durability, queued_prompt_has_durability_hold,
};
use crate::runtime::MailboxNotificationDelivery;
use crate::session_interaction::{QueuedPromptRecord, QueuedPromptSource, sync_pending_prompts};
use crate::state::AppState;
use crate::turns::stamp_now;
use crate::wire::{
    Agent, ApiError, ApiErrorKind, SessionStatus, SubmitDelegationReviewResultRequest,
};
use crate::wire_messages::{MailboxMessageSource, MessageSource, PendingPrompt};
#[cfg(test)]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use uuid::Uuid;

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
        self.receipt_note = Some(mailbox_send_receipt_note(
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
            .expect("mailbox dispatch finalization mutex poisoned");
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

impl AppState {
    /// Rejoins stale mailbox participant rows for a live local root session.
    ///
    /// `left_at` is deletion-owned state. Older send-time liveness probes
    /// could set it after a transient classification miss, so every ordinary
    /// mailbox interaction repairs those historical rows after validating
    /// the current in-memory session. The second validation closes the race
    /// with deletion or any other transition that makes the session ineligible;
    /// every failed revalidation restores `left_at`.
    pub(crate) fn ensure_mailbox_session_active(
        &self,
        session_id: &str,
    ) -> std::result::Result<(), ApiError> {
        let validate = || {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session_id)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &inner.sessions[index];
            if record.hidden
                || !record.is_local_session()
                || record.session.parent_delegation_id.is_some()
                || inner
                    .find_delegation_index_by_child_session_id(session_id)
                    .is_some()
            {
                return Err(ApiError::bad_request(
                    "mailbox participant must be a local root session",
                ));
            }
            Ok(())
        };

        validate()?;
        let reactivated_rows = self
            .mailbox_store
            .reactivate_session_rows(session_id)
            .map_err(mailbox_api_error)?;
        if let Err(err) = validate() {
            if let Err(mark_err) = self
                .mailbox_store
                .restore_reactivated_session_rows(session_id, &reactivated_rows)
            {
                eprintln!(
                    "mailbox cleanup> failed restoring reactivated participant markers for \
                     `{session_id}` after concurrent recovery: {mark_err:#}"
                );
            }
            return Err(err);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn append_mailbox_message_and_notify(
        &self,
        sender_session_id: &str,
        request: SendMailboxMessageRequest,
    ) -> std::result::Result<MailboxAppendReceipt, ApiError> {
        self.append_native_mailbox_message_and_notify(
            sender_session_id,
            request,
            NativeMailboxNamespace::Standalone,
        )
    }

    #[cfg(test)]
    pub(crate) fn append_native_mailbox_message_and_notify(
        &self,
        sender_session_id: &str,
        request: SendMailboxMessageRequest,
        namespace: NativeMailboxNamespace,
    ) -> std::result::Result<MailboxAppendReceipt, ApiError> {
        self.append_native_mailbox_message_with_test_custody(
            sender_session_id,
            request,
            namespace,
            None,
        )
    }

    pub(crate) fn append_native_mailbox_message_with_test_custody(
        &self,
        sender_session_id: &str,
        request: SendMailboxMessageRequest,
        namespace: NativeMailboxNamespace,
        custody: Option<MailboxTestSendCustody>,
    ) -> Result<MailboxAppendReceipt, ApiError> {
        let custody = custody
            .map(|captured| {
                let recipient = self
                    .native_mailbox_relay_descriptor(&request.target_session_id)?
                    .principal;
                captured.for_recipient(&recipient)
            })
            .transpose()?;
        if request
            .class
            .as_deref()
            .is_some_and(|class| class != "routine")
        {
            return Err(ApiError::bad_request(
                "durable mailboxes currently support only class `routine`; STOP/urgent delivery is not active",
            ));
        }
        let (sender_name, target_name) =
            self.mailbox_peer_names(sender_session_id, &request.target_session_id)?;
        let creations = self
            .native_mailbox_creations([sender_session_id, &request.target_session_id], namespace)?;
        self.ensure_mailbox_session_active(sender_session_id)?;
        self.ensure_mailbox_session_active(&request.target_session_id)?;
        let input = MailboxAppendInput {
            sender_session_id: sender_session_id.to_owned(),
            sender_name: sender_name.clone(),
            target_session_id: request.target_session_id.clone(),
            target_name,
            body: request.message,
            idempotency_key: request.idempotency_key,
            topic: request.topic,
            state_stamp: request.state_stamp,
        };
        let appended = self
            .mailbox_store
            .append_with_test_request_custody(
                &input,
                custody.as_ref().map(|captured| &captured.payload),
                custody
                    .as_ref()
                    .and_then(|captured| captured.sender_scope.as_ref()),
                || {
                    let guard = self.authorize_native_mailbox(
                        [sender_session_id, &input.target_session_id],
                        &creations,
                        namespace,
                    )?;
                    if let Some(captured) = &custody {
                        captured
                            .validate_locked(&guard, sender_session_id)
                            .map_err(|error| relay_store_error(&error.message))?;
                    }
                    Ok(guard)
                },
                |transaction, _| {
                    if matches!(namespace, NativeMailboxNamespace::Local)
                        && native_sender_has_domain_intent(
                            transaction,
                            sender_session_id,
                            &creations[0],
                            &input.idempotency_key,
                        )?
                    {
                        return Err(federation_delivery_conflict());
                    }
                    Ok(())
                },
            )
            .map_err(mailbox_api_error)?;
        self.finish_mailbox_append_and_notify(
            sender_session_id,
            &input.target_session_id,
            &input,
            appended,
            custody.is_some(),
        )
    }

    /// A held wake may name an existing provider-capacity recovery, but it
    /// remains unwoken. Other holds keep the ordinary durable-but-not-woken
    /// disposition; stored control history never supplies a retry owner.
    pub(crate) fn mailbox_held_wake_disposition(
        &self,
        target_session_id: &str,
    ) -> Option<&'static str> {
        let disposition = self.mailbox_queued_wake_disposition(target_session_id);
        (disposition == "waitingForProviderCapacity").then_some(disposition)
    }

    /// The disposition of a mailbox wake that was queued rather than started:
    /// behind a turn that is running, or held, when no turn runs and the
    /// session's queue is paused (a retained prompt, a Stop, or a failed
    /// mailbox turn). Provider-capacity recovery keeps its existing distinct
    /// disposition. Neither stored control history nor acknowledgement
    /// authorizes a queued wake to pass a pause.
    pub(crate) fn mailbox_queued_wake_disposition(&self, target_session_id: &str) -> &'static str {
        let inner = self.inner.lock().expect("state mutex poisoned");
        if inner
            .find_session_index(target_session_id)
            .is_some_and(|index| {
                inner.sessions[index]
                    .provider_capacity_retry
                    .as_ref()
                    .is_some_and(|retry| {
                        retry.due_at.is_some() || (retry.recovering && !retry.dispatched)
                    })
            })
        {
            return "waitingForProviderCapacity";
        }
        let held = inner
            .find_session_index(target_session_id)
            .map(|index| &inner.sessions[index])
            .is_some_and(|record| {
                record.orchestrator_auto_dispatch_blocked
                    && !matches!(
                        record.session.status,
                        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                    )
            });
        if held {
            "heldBehindPausedQueue"
        } else {
            "queuedBehindActiveTurn"
        }
    }

    pub(crate) fn mailbox_peer_names(
        &self,
        sender_session_id: &str,
        target_session_id: &str,
    ) -> std::result::Result<(String, String), ApiError> {
        if !matches!(mailbox_reference_handle(target_session_id), Ok(None)) {
            return Err(ApiError::not_found(
                "mailbox reference requires explicit resolution",
            ));
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let sender_index = inner
            .find_session_index(sender_session_id)
            .ok_or_else(|| ApiError::not_found("sender session not found"))?;
        let target_index = inner
            .find_session_index(target_session_id)
            .ok_or_else(|| ApiError::not_found("target session not found"))?;
        for (label, index) in [("sender", sender_index), ("target", target_index)] {
            let record = &inner.sessions[index];
            if record.hidden
                || !record.is_local_session()
                || record.session.parent_delegation_id.is_some()
                || inner
                    .find_delegation_index_by_child_session_id(&record.session.id)
                    .is_some()
            {
                return Err(ApiError::bad_request(format!(
                    "{label} must be a local root session"
                )));
            }
        }
        if sender_session_id == target_session_id {
            return Err(ApiError::bad_request(
                "mailbox messages must target another session",
            ));
        }
        Ok((
            inner.sessions[sender_index].session.name.clone(),
            inner.sessions[target_index].session.name.clone(),
        ))
    }

    pub(crate) fn mailbox_participants_still_active(
        &self,
        sender_session_id: &str,
        target_session_id: &str,
    ) -> (bool, bool) {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let active = |session_id: &str| {
            inner.find_session_index(session_id).is_some_and(|index| {
                let record = &inner.sessions[index];
                !record.hidden
                    && record.is_local_session()
                    && record.session.parent_delegation_id.is_none()
                    && inner
                        .find_delegation_index_by_child_session_id(session_id)
                        .is_none()
            })
        };
        (active(sender_session_id), active(target_session_id))
    }

    fn reconcile_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
        recovery: MailboxWakeupRecovery,
    ) -> Result<bool> {
        let mut wakeups = Vec::new();
        for key in self.local_mailbox_storage_keys(session_id) {
            wakeups.extend(self.mailbox_store.wakeups_for_session(&key, recovery)?);
        }
        self.queue_mailbox_wakeups_for_session(session_id, wakeups, recovery)
    }

    pub(crate) fn requeue_rejected_mailbox_notification(
        &self,
        notification: &MailboxNotificationDelivery,
    ) -> Result<bool> {
        self.requeue_mailbox_notification_with_rejection(notification, false)
    }

    pub(crate) fn requeue_mailbox_notification_with_rejection(
        &self,
        notification: &MailboxNotificationDelivery,
        known_rejected: bool,
    ) -> Result<bool> {
        if MailboxRelayLocator::decode(&notification.mailbox_id, false)
            .map_err(|error| anyhow!(error.message))?
            .is_some()
        {
            return self.requeue_native_mailbox_relay_notification(notification, known_rejected);
        }
        let Some(storage_key) =
            self.local_mailbox_storage_key(&notification.session_id, &notification.mailbox_id)?
        else {
            return Ok(false);
        };
        let Some(wakeup) = self.mailbox_store.failed_mailbox_wakeup(
            &storage_key,
            &notification.mailbox_id,
            notification.through_sequence,
            notification.typed_test_request && known_rejected,
        )?
        else {
            return Ok(false);
        };
        let outcome = self.queue_mailbox_wakeups_for_session_outcome(
            &notification.session_id,
            vec![wakeup],
            MailboxWakeupRecovery::NeverWoken,
            true,
        )?;
        if outcome.accepted {
            self.mailbox_store.mark_failed_delivery_recovered_through(
                &storage_key,
                &notification.mailbox_id,
                notification.through_sequence,
            )?;
        }
        Ok(outcome.changed)
    }

    pub(crate) fn queue_mailbox_wakeups_for_session(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
    ) -> Result<bool> {
        Ok(self
            .queue_mailbox_wakeups_for_session_outcome(session_id, wakeups, recovery, false)?
            .changed)
    }

    pub(crate) fn queue_mailbox_wakeups_for_session_outcome(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
    ) -> Result<MailboxWakeQueueOutcome> {
        self.queue_mailbox_wakeups_for_binding_outcome(
            session_id,
            wakeups,
            recovery,
            promote_existing_to_front,
            None,
        )
    }

    pub(crate) fn queue_mailbox_wakeups_for_binding_outcome(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
        expected_binding: Option<&FederationMailboxBinding>,
    ) -> Result<MailboxWakeQueueOutcome> {
        self.queue_mailbox_wakeups_for_native_outcome(
            session_id,
            wakeups,
            recovery,
            promote_existing_to_front,
            expected_binding,
            None,
        )
    }

    pub(crate) fn queue_mailbox_wakeups_for_native_outcome(
        &self,
        session_id: &str,
        wakeups: Vec<MailboxUnreadWakeup>,
        recovery: MailboxWakeupRecovery,
        promote_existing_to_front: bool,
        expected_binding: Option<&FederationMailboxBinding>,
        expected_relay: Option<(
            &MailboxRelayPrincipal,
            Option<&FederationLinkLease>,
            &FederationPeerSnapshot,
        )>,
    ) -> Result<MailboxWakeQueueOutcome> {
        let mut owned_wakeups = Vec::with_capacity(wakeups.len());
        for wakeup in wakeups {
            let key = if let Some((principal, _, _)) = expected_relay {
                Some(principal.participant_key())
            } else {
                self.local_mailbox_storage_key(session_id, &wakeup.mailbox_id)?
            };
            if expected_binding
                .is_some_and(|binding| key.as_ref() != Some(&binding.participant_key()))
            {
                continue;
            }
            // Queue insertion retains its root/lease guards below. A missing
            // store row must not change accepted carrier ordering; only a
            // proven storage owner may receive the recovery bookkeeping.
            let segment = if let Some((principal, _, _)) = expected_relay
                && !wakeup.typed_test_request
                && let Some(locator) = MailboxRelayLocator::decode(&wakeup.mailbox_id, false)
                    .map_err(|error| anyhow!(error.message))?
            {
                MailboxRelayWakeSegment::read(
                    &*self.mailbox_store.connection()?,
                    principal,
                    &locator.id,
                    wakeup.sequence,
                )?
            } else if expected_relay.is_none()
                && !wakeup.typed_test_request
                && let Some(key) = &key
            {
                MailboxRelayWakeSegment::local(
                    &*self.mailbox_store.connection()?,
                    key,
                    &wakeup.mailbox_id,
                    wakeup.sequence,
                )?
            } else {
                MailboxRelayWakeSegment::default()
            };
            owned_wakeups.push((wakeup, key, segment));
        }
        let wakeups = owned_wakeups;
        if wakeups.is_empty() {
            return Ok(MailboxWakeQueueOutcome::default());
        }

        let mut prefix_refreshes = 0;
        loop {
            // Queue eligibility includes relay authority, unlike the generic
            // delivery-state predicate. Observe it off-lock through the dispatch
            // owner; an unrelated fenced carrier remains owed but cannot trap a
            // new runnable wake. This observation grants no dispatch authority.
            let observed_prefix = if promote_existing_to_front {
                Vec::new()
            } else {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner
                    .find_session_index(session_id)
                    .map(|index| mailbox_fifo_prefix(&inner.sessions[index]))
                    .unwrap_or_default()
            };
            let relay_candidates = observed_prefix
                .iter()
                .filter_map(|(id, source)| {
                    let (mailbox, sequence) = source.as_ref()?;
                    mailbox.starts_with("relay-mailbox-").then(|| {
                        (
                            id.clone(),
                            MailboxNotificationDelivery {
                                typed_test_request: false,
                                session_id: session_id.to_owned(),
                                mailbox_id: mailbox.clone(),
                                through_sequence: *sequence,
                            },
                        )
                    })
                })
                .map(|(id, notification)| {
                    let authority = self.prepare_mailbox_relay_dispatch_authority(&notification);
                    (id, notification, authority)
                })
                .collect::<Vec<_>>();
            #[cfg(test)]
            if let Some(hook) =
                TEST_MAILBOX_AFTER_PREFIX_OBSERVATION.with(|hook| hook.borrow_mut().take())
            {
                hook();
            }
            let relay_link = expected_relay
                .and_then(|(_, lease, _)| lease)
                .map(|lease| {
                    let guard = lease
                        .channel
                        .state
                        .lock()
                        .expect("federation link mutex poisoned");
                    if guard.incarnation.as_deref() != Some(lease.incarnation.as_str())
                        || guard.recorded_incarnation.as_deref() != Some(lease.incarnation.as_str())
                    {
                        return Err(relay_store_error(
                            "native mailbox notification link changed",
                        ));
                    }
                    Ok(guard)
                })
                .transpose()?;
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_visible_session_index(session_id) else {
                return Ok(MailboxWakeQueueOutcome::default());
            };
            if let Some((principal, lease, peer)) = expected_relay {
                let current = federation_snapshot_locked(&inner, &peer.peer.host_id)
                    .map_err(|error| relay_store_error(&error.message))?;
                if !mailbox_relay_peer_current_locked(&inner, &current, peer.enrollment_generation)
                    || !same_mailbox_relay_enrollment(peer, &current)
                {
                    return Err(relay_store_error(
                        "native relay wake enrollment changed before queue admission",
                    ));
                }
                if !inner.preferences.federation.enabled
                    || principal.native_session_id != session_id
                    || inner.federation.local.as_ref() != Some(&principal.host)
                    || inner.sessions[index].federation_native_creation_id
                        != principal.native_creation_id
                {
                    return Ok(MailboxWakeQueueOutcome::default());
                }
                if let Some(lease) = lease {
                    self.refresh_federation_transport_snapshot_locked(
                        &inner,
                        &lease.channel.transport_basis(),
                        &lease.incarnation,
                    )
                    .map_err(|error| relay_store_error(&error.message))?;
                }
            }
            if let Some(binding) = expected_binding {
                // Revalidate while applying the queue change, after all store I/O.
                // A delayed committed wake never targets a recreated native root.
                if inner.sessions[index].mailbox_binding() != Some(binding)
                    || inner
                        .federation
                        .mailbox_directory
                        .get(&binding.participant_key())
                        .is_none_or(|row| {
                            row.binding != *binding
                                || !federation_mailbox_participant_current_locked(&inner, row)
                        })
                {
                    return Ok(MailboxWakeQueueOutcome::default());
                }
            }
            if !inner.sessions[index].is_local_session()
                || inner.sessions[index].session.parent_delegation_id.is_some()
                || inner
                    .find_delegation_index_by_child_session_id(session_id)
                    .is_some()
            {
                return Ok(MailboxWakeQueueOutcome::default());
            }

            if !promote_existing_to_front
                && mailbox_fifo_prefix(&inner.sessions[index]) != observed_prefix
            {
                // Releasing both guards is essential: preparing a newly exposed
                // carrier performs store I/O and takes the dispatch owner's locks.
                drop(inner);
                drop(relay_link);
                prefix_refreshes += 1;
                if prefix_refreshes >= 3 {
                    // No queue mutation occurred. The durable producer retains
                    // its unconfirmed wake and can retry through its existing owner.
                    return Err(anyhow!(
                        "mailbox queue changed during FIFO admission; wake remains owed"
                    ));
                }
                continue;
            }
            let fenced_relays = relay_candidates
                .iter()
                .filter_map(|(id, notification, authority)| {
                    let fenced = match authority {
                        Ok(Some(authority)) => {
                            mailbox_fifo_authority_is_fenced(authority.validate_locked(&inner))
                        }
                        Ok(None) => false,
                        Err(error) if error.status.is_client_error() => true,
                        Err(error) => {
                            eprintln!(
                                "mailbox> FIFO authority observation unavailable: {}",
                                mailbox_preview(&error.message)
                            );
                            false
                        }
                    };
                    fenced.then(|| {
                        (
                            id.as_str(),
                            notification.mailbox_id.as_str(),
                            notification.through_sequence,
                        )
                    })
                })
                .collect::<Vec<_>>();
            let mut changed = false;
            let mut recovered_through = Vec::with_capacity(wakeups.len());
            for (wakeup, storage_key, segment) in wakeups {
                let typed = wakeup.typed_test_request
                    && (expected_relay.is_some()
                        || inner.sessions[index].session.agent == Agent::Codex);
                if inner.sessions[index]
                    .cancelled_typed_mailbox_messages
                    .contains(&wakeup.message_id)
                {
                    continue;
                }
                recovered_through.push((
                    wakeup.mailbox_id.clone(),
                    wakeup.sequence,
                    storage_key,
                    typed,
                    segment,
                ));
                if inner.sessions[index]
                    .active_turn_mailbox_notification
                    .as_ref()
                    .is_some_and(|active| {
                        active.mailbox_id == wakeup.mailbox_id
                            && if typed {
                                active.typed_test_request
                                    && active.through_sequence == wakeup.sequence
                            } else {
                                !active.typed_test_request
                                    && active.through_sequence >= wakeup.sequence
                                    && segment.contains(active.through_sequence)
                            }
                    })
                {
                    // A successor turn already owns this mailbox boundary. The
                    // failed delivery is covered, but queuing it again would
                    // duplicate the live wake after the terminal transition.
                    continue;
                }
                let text = if wakeup.unread_count == 0 {
                    mailbox_continuation_notification_text(
                        &wakeup.mailbox_id,
                        wakeup.sequence,
                        &wakeup.sender_name,
                        wakeup.topic.as_deref(),
                    )
                } else {
                    mailbox_notification_text(
                        &wakeup.mailbox_id,
                        wakeup.unread_count,
                        wakeup.sequence,
                        &wakeup.sender_name,
                        wakeup.topic.as_deref(),
                    )
                };
                let source = MessageSource::mailbox(
                    wakeup.sender_session_id,
                    wakeup.sender_name,
                    MailboxMessageSource {
                        mailbox_id: wakeup.mailbox_id.clone(),
                        message_id: wakeup.message_id,
                        sequence: wakeup.sequence,
                        unread_count: wakeup.unread_count,
                    },
                );
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                if typed
                    && record.queued_prompts.iter().any(|queued| {
                        queued.source == QueuedPromptSource::TypedMailbox
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .zip(source.mailbox.as_ref())
                                .is_some_and(|(saved, incoming)| {
                                    saved.message_id == incoming.message_id
                                })
                    })
                {
                    continue;
                }
                // A retained request is immutable, but it still covers its original
                // boundary. Recovery of that same wake must not append a duplicate.
                if record.queued_prompts.iter().any(|queued| {
                    !typed
                        && queued.has_stored_history()
                        && queued
                            .pending_prompt
                            .source
                            .as_ref()
                            .and_then(|source| source.mailbox.as_ref())
                            .is_some_and(|mailbox| {
                                mailbox.mailbox_id == wakeup.mailbox_id
                                    && segment.contains(mailbox.sequence)
                                    && relay_wake_covers_boundary(
                                        queued,
                                        mailbox.sequence,
                                        wakeup.sequence,
                                        typed,
                                    )
                            })
                }) {
                    continue;
                }
                // An entry enqueued with a durability prerequisite keeps the
                // content proven durable; it is never rewritten as a wake.
                let durability_holds = &record.queued_prompt_durability_holds;
                let following = record
                    .queued_prompts
                    .iter()
                    .position(|queued| {
                        queued.source == QueuedPromptSource::TypedMailbox
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|source| {
                                    source.mailbox_id == wakeup.mailbox_id
                                        && source.sequence > wakeup.sequence
                                })
                    })
                    .unwrap_or(record.queued_prompts.len());
                let coalescing_floor = record
                    .queued_prompts
                    .iter()
                    .take(following)
                    .rposition(|queued| queued.source == QueuedPromptSource::TypedMailbox)
                    .map_or(0, |position| position + 1);
                if let Some((existing_index, _)) = record
                    .queued_prompts
                    .iter()
                    .enumerate()
                    .take(following)
                    .skip(coalescing_floor)
                    .find(|(_, queued)| {
                        !typed
                            && !queued.has_stored_history()
                            && !durability_holds.contains_key(&queued.pending_prompt.id)
                            && queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|candidate| candidate.mailbox.as_ref())
                                .is_some_and(|mailbox| {
                                    mailbox.mailbox_id == wakeup.mailbox_id
                                        && segment.contains(mailbox.sequence)
                                })
                    })
                {
                    let mut existing = record
                        .queued_prompts
                        .remove(existing_index)
                        .expect("queued mailbox index should remain valid");
                    let existing_sequence = existing
                        .pending_prompt
                        .source
                        .as_ref()
                        .and_then(|candidate| candidate.mailbox.as_ref())
                        .map_or(0, |mailbox| mailbox.sequence);
                    if existing_sequence > wakeup.sequence {
                        // A narrower recovery query can legitimately find an older
                        // never-woken row while a newer wake is already queued.
                        // The existing wake covers that row; never regress the
                        // prompt's receipt metadata to the older sequence.
                    } else if existing.pending_prompt.text != text
                        || existing.pending_prompt.source.as_ref() != Some(&source)
                    {
                        existing.pending_prompt.timestamp = stamp_now();
                        existing.pending_prompt.text = text;
                        existing.pending_prompt.source = Some(source);
                        changed = true;
                    }
                    // Like an Engram-retained head, a head held for its
                    // durability acknowledgement is never overtaken.
                    if promote_existing_to_front
                        && !record
                            .queued_prompts
                            .front()
                            .is_some_and(QueuedPromptRecord::has_stored_history)
                        && !queued_head_held_for_durability(record)
                    {
                        record.queued_prompts.push_front(existing);
                        changed |= existing_index != 0;
                    } else {
                        record.queued_prompts.insert(existing_index, existing);
                    }
                    continue;
                }

                let prompt_id = inner.next_message_id();
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                let mut insert_at = mailbox_fifo_protected_floor(record);
                // New arrivals join the leading runnable mailbox run in FIFO
                // order. A user prompt or protected entry remains a barrier.
                // Failed-delivery recovery still restores the dispatched carrier
                // ahead of its successors, as the existing recovery owner requires.
                if !promote_existing_to_front {
                    while record.queued_prompts.get(insert_at).is_some_and(|queued| {
                        mailbox_fifo_entry_is_runnable(record, queued)
                            && !queued
                                .pending_prompt
                                .source
                                .as_ref()
                                .and_then(|source| source.mailbox.as_ref())
                                .is_some_and(|mailbox| {
                                    (mailbox.mailbox_id == wakeup.mailbox_id
                                        && mailbox.sequence > wakeup.sequence
                                        && (typed
                                            || queued.source == QueuedPromptSource::TypedMailbox
                                            || !segment.contains(mailbox.sequence)))
                                        || fenced_relays.iter().any(|(id, name, sequence)| {
                                            *id == queued.pending_prompt.id
                                                && *name == mailbox.mailbox_id
                                                && *sequence == mailbox.sequence
                                        })
                                })
                    }) {
                        insert_at += 1;
                    }
                }
                record.queued_prompts.insert(
                    insert_at,
                    QueuedPromptRecord {
                        engram_ordinary_handoff: false,
                        engram_waiting: false,
                        promoted_message_index: None,
                        promotion_disposition_known: true,
                        engram_bind: None,
                        engram_evaluate: None,
                        engram_interrupted: false,
                        source: if typed {
                            QueuedPromptSource::TypedMailbox
                        } else {
                            QueuedPromptSource::Mailbox
                        },
                        attachments: Vec::new(),
                        pending_prompt: PendingPrompt {
                            engram_interrupted: false,
                            is_engram_retained: false,
                            attachments: Vec::new(),
                            id: prompt_id,
                            timestamp: stamp_now(),
                            text,
                            expanded_text: None,
                            source: Some(source),
                        },
                    },
                );
                changed = true;
            }
            let mut relay_owner = None;
            let mut local_head_owner = None;
            if let Some((principal, _, _)) = expected_relay {
                for (mailbox, sequence, _, typed, segment) in &recovered_through {
                    let Some(locator) = MailboxRelayLocator::decode(mailbox, false)
                        .map_err(|error| anyhow!(error.message))?
                    else {
                        continue;
                    };
                    let record = &inner.sessions[index];
                    let covered = record.queued_prompts.iter().any(|queued| {
                        queued
                            .pending_prompt
                            .source
                            .as_ref()
                            .and_then(|source| source.mailbox.as_ref())
                            .is_some_and(|source| {
                                source.mailbox_id == *mailbox
                                    && segment.contains(source.sequence)
                                    && relay_wake_covers_boundary(
                                        queued,
                                        source.sequence,
                                        *sequence,
                                        *typed,
                                    )
                            })
                    });
                    if covered {
                        // Record before releasing the same lock that first exposes
                        // the cancellable carrier, even if either later write fails.
                        self.mailbox_store.note_live_mailbox_relay_queued(
                            principal,
                            &locator.id,
                            *sequence,
                        );
                        relay_owner = relay_owner.or_else(|| {
                            MailboxRelayDrainOwner::capture_boundary(
                                record,
                                &locator.home,
                                &locator.id,
                                *sequence,
                                *typed,
                                *segment,
                                self.federation_executor_wake_signal.clone(),
                            )
                        });
                        if relay_owner.is_none() {
                            // A relay joining behind a dormant local mailbox must
                            // drive that exact head, not bypass it or a user barrier.
                            local_head_owner = local_mailbox_head_for_relay(
                                record,
                                &locator.home,
                                &locator.id,
                                *sequence,
                                *typed,
                                *segment,
                            );
                        }
                    }
                }
            }
            if changed {
                let record = inner
                    .session_mut_by_index(index)
                    .expect("session index should be valid");
                sync_pending_prompts(record);
                self.commit_locked(&mut inner)?;
            }
            drop(inner);
            drop(relay_link);
            for (mailbox_id, sequence, storage_key, _, _) in recovered_through {
                if expected_relay.is_some() {
                    continue;
                }
                let Some(storage_key) = storage_key else {
                    continue;
                };
                self.mailbox_store.mark_notifications_recovered_through(
                    &storage_key,
                    &mailbox_id,
                    sequence,
                    recovery,
                )?;
            }
            return Ok(MailboxWakeQueueOutcome {
                accepted: true,
                changed,
                relay_owner,
                local_head_owner,
            });
        }
    }

    pub(crate) fn reconcile_never_woken_mailbox_notifications_for_session(
        &self,
        session_id: &str,
    ) -> Result<bool> {
        self.reconcile_mailbox_wakeups_for_session(session_id, MailboxWakeupRecovery::NeverWoken)
    }

    /// Revalidates the queue head against the durable participant cursor.
    ///
    /// A mailbox wake can sit behind a long-running turn while the receiver
    /// independently reads and acknowledges the same mailbox. Acknowledgement
    /// advances the data cursor only: an accepted wake whose mail is all
    /// acknowledged stays as the continuation turn, with text that claims no
    /// unread mail. It is dropped only when its boundary row is no longer
    /// visible or the row's delivery record shows a handoff already covered
    /// it. Returns `true` when the queue head changed and the caller should
    /// inspect it again.
    pub(crate) fn revalidate_front_mailbox_wakeup_for_session(
        &self,
        session_id: &str,
    ) -> Result<bool> {
        let Some(read) = self.read_front_mailbox_revalidation(session_id)? else {
            return Ok(false);
        };
        self.apply_front_mailbox_revalidation(session_id, read)
    }

    /// Snapshots the queue head under the state lock, then reads its mailbox
    /// off the lock. Never hold the mailbox connection mutex together with
    /// StateInner.
    pub(crate) fn read_front_mailbox_revalidation(
        &self,
        session_id: &str,
    ) -> Result<Option<FrontMailboxRevalidation>> {
        let Some(head) = ({
            let inner = self.inner.lock().expect("state mutex poisoned");
            // An entry enqueued with a durability prerequisite keeps the
            // content proven durable: revalidation never rewrites or drops it.
            inner
                .find_session_index(session_id)
                .and_then(|index| {
                    let record = &inner.sessions[index];
                    dispatch_queue_position(&inner, index)
                        .and_then(|position| record.queued_prompts.get(position))
                        .filter(|queued| {
                            !queued.has_stored_history()
                                && !queued_prompt_has_durability_hold(record, queued)
                        })
                })
                .and_then(|queued| {
                    let mailbox = queued.pending_prompt.source.as_ref()?.mailbox.as_ref()?;
                    Some(FrontMailboxHead {
                        typed: queued.source == QueuedPromptSource::TypedMailbox,
                        prompt_id: queued.pending_prompt.id.clone(),
                        mailbox_id: mailbox.mailbox_id.clone(),
                        message_id: mailbox.message_id.clone(),
                        sequence: mailbox.sequence,
                        text: queued.pending_prompt.text.clone(),
                        source: queued.pending_prompt.source.clone(),
                    })
                })
        }) else {
            return Ok(None);
        };
        if let Some(locator) = MailboxRelayLocator::decode(&head.mailbox_id, false)
            .map_err(|error| anyhow!(error.message))?
        {
            return self.read_native_mailbox_relay_revalidation(session_id, head, &locator);
        }
        let Some(storage_key) = self.local_mailbox_storage_key(session_id, &head.mailbox_id)?
        else {
            return Ok(None);
        };
        let wakeup = if head.typed {
            self.mailbox_store
                .unread_wakeup_for_mailbox_through(&storage_key, &head.mailbox_id, head.sequence)?
                .filter(|row| row.message_id == head.message_id)
        } else {
            self.mailbox_store.unread_wakeup_before_next_typed(
                &storage_key,
                &head.mailbox_id,
                Some(head.sequence),
            )?
        };
        let boundary = match wakeup {
            Some(_) => None,
            None => self.mailbox_store.mailbox_wake_boundary(
                &storage_key,
                &head.mailbox_id,
                &head.message_id,
            )?,
        };
        Ok(Some(FrontMailboxRevalidation {
            head,
            wakeup,
            boundary,
        }))
    }

    /// Applies an off-lock read to the queue head it was taken from.
    ///
    /// The read is optimistic. It applies only while the head is unchanged
    /// since the snapshot: same prompt, text and source. A send or an
    /// acknowledgement that rewrote the head in the meantime keeps the head's
    /// identity and boundary, so identity alone cannot tell; any such change
    /// makes the caller re-inspect instead of writing the older snapshot back.
    pub(crate) fn apply_front_mailbox_revalidation(
        &self,
        session_id: &str,
        read: FrontMailboxRevalidation,
    ) -> Result<bool> {
        let FrontMailboxRevalidation {
            head,
            wakeup,
            boundary,
        } = read;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session_id) else {
            return Ok(false);
        };
        let position = dispatch_queue_position(&inner, index);
        let front_matches = position
            .and_then(|position| inner.sessions[index].queued_prompts.get(position))
            .is_some_and(|queued| {
                queued.pending_prompt.id == head.prompt_id
                    && queued.pending_prompt.text == head.text
                    && queued.pending_prompt.source == head.source
            });
        if !front_matches {
            return Ok(true);
        }
        let FrontMailboxHead {
            mailbox_id,
            message_id: head_message_id,
            sequence: head_sequence,
            ..
        } = head;
        // Authorization may have been prepared during the off-lock mailbox
        // read. Its text/source is now replay input, not a coalescible wake.
        // The same holds for an entry that took a durability hold meanwhile.
        if position
            .and_then(|position| inner.sessions[index].queued_prompts.get(position))
            .is_some_and(|queued| {
                queued.has_stored_history()
                    || queued_prompt_has_durability_hold(&inner.sessions[index], queued)
            })
        {
            return Ok(false);
        }

        let Some(wakeup) = wakeup else {
            let record = inner
                .session_mut_by_index(index)
                .expect("session index should be valid");
            let queued = record
                .queued_prompts
                .get_mut(position.expect("validated mailbox queue position"))
                .expect("validated mailbox queue head should exist");
            let Some(boundary) = boundary.filter(|boundary| !boundary.delivered) else {
                record
                    .queued_prompts
                    .remove(position.expect("validated mailbox queue position"));
                sync_pending_prompts(record);
                self.commit_locked(&mut inner)?;
                return Ok(true);
            };
            let changed = rewrite_queued_wake_as_continuation(
                queued,
                &mailbox_id,
                &head_message_id,
                head_sequence,
                boundary,
            );
            if changed {
                sync_pending_prompts(record);
                self.commit_locked(&mut inner)?;
            }
            return Ok(false);
        };

        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        let queued = record
            .queued_prompts
            .get_mut(position.expect("validated mailbox queue position"))
            .expect("validated mailbox queue head should exist");
        let text = mailbox_notification_text(
            &wakeup.mailbox_id,
            wakeup.unread_count,
            wakeup.sequence,
            &wakeup.sender_name,
            wakeup.topic.as_deref(),
        );
        let source = MessageSource::mailbox(
            wakeup.sender_session_id,
            wakeup.sender_name,
            MailboxMessageSource {
                mailbox_id: wakeup.mailbox_id,
                message_id: wakeup.message_id,
                sequence: wakeup.sequence,
                unread_count: wakeup.unread_count,
            },
        );
        if queued.pending_prompt.text != text
            || queued.pending_prompt.source.as_ref() != Some(&source)
        {
            queued.pending_prompt.timestamp = stamp_now();
            queued.pending_prompt.text = text;
            queued.pending_prompt.source = Some(source);
            sync_pending_prompts(record);
            self.commit_locked(&mut inner)?;
        }
        Ok(false)
    }

    /// Revalidate mailbox heads without making their side channel an executor.
    ///
    /// Ordinary mailbox failures are best-effort. A relay carrier stays held
    /// on unavailable authority; its typed hold is nonfatal to generic drains.
    pub(crate) fn revalidate_queued_mailbox_wakeups_before_dispatch(
        &self,
        session_id: &str,
    ) -> Result<()> {
        if let Err(error) = self.settle_covered_mailbox_continuations(session_id, None) {
            eprintln!("mailbox coverage> deferred at drain: {error:#}");
        }
        loop {
            match self.revalidate_front_mailbox_wakeup_for_session(session_id) {
                Ok(true) => continue,
                Ok(false) => return Ok(()),
                Err(err) => {
                    eprintln!(
                        "mailbox> failed revalidating queued notification for `{session_id}`: {err:#}"
                    );
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    if inner
                        .find_session_index(session_id)
                        .and_then(|index| inner.sessions[index].queued_prompts.front())
                        .and_then(|queued| queued.pending_prompt.source.as_ref())
                        .and_then(|source| source.mailbox.as_ref())
                        .is_some_and(|source| source.mailbox_id.starts_with("relay-mailbox-"))
                    {
                        return Err(mailbox_relay_admission_held(err));
                    }
                    return Ok(());
                }
            }
        }
    }

    pub(crate) fn reconcile_unread_mailbox_wakeups_after_boot(&self) {
        let session_ids = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .sessions
                .iter()
                .filter(|record| {
                    !record.hidden
                        && record.is_local_session()
                        && record.session.parent_delegation_id.is_none()
                        && inner
                            .find_delegation_index_by_child_session_id(&record.session.id)
                            .is_none()
                })
                .map(|record| record.session.id.clone())
                .collect::<Vec<_>>()
        };
        for session_id in session_ids {
            if let Err(err) = self.reconcile_mailbox_wakeups_for_session(
                &session_id,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            ) {
                eprintln!(
                    "mailbox> failed recovering unread notification for `{session_id}` after boot: {err:#}"
                );
            }
        }
    }

    pub(crate) fn mark_mailbox_notification_delivered(
        &self,
        notification: &MailboxNotificationDelivery,
    ) {
        if matches!(
            MailboxRelayLocator::decode(&notification.mailbox_id, false),
            Ok(Some(_))
        ) {
            if let Err(error) = self.mark_native_mailbox_relay_handoff(notification) {
                eprintln!("native mailbox relay handoff metadata remains unsettled: {error:#}");
            }
            return;
        }
        let storage_key = match self
            .local_mailbox_storage_key(&notification.session_id, &notification.mailbox_id)
        {
            Ok(Some(key)) => key,
            Ok(None) => return,
            Err(error) => {
                eprintln!("mailbox> failed selecting delivered notification owner: {error:#}");
                return;
            }
        };
        if let Err(err) = self.mailbox_store.mark_notifications_delivered_through(
            &storage_key,
            &notification.mailbox_id,
            notification.through_sequence,
        ) {
            eprintln!(
                "mailbox> failed marking notification delivered through #{} for `{}`: {err:#}",
                notification.through_sequence, notification.session_id
            );
        }
    }
}

pub(crate) fn mailbox_notification_text(
    mailbox_id: &str,
    unread_count: u64,
    sequence: u64,
    sender_name: &str,
    topic: Option<&str>,
) -> String {
    // Display metadata is bounded and single-line; durable fields stay intact.
    // The protocol is taught by tools/help and managed instructions, not wakes.
    let sender_name = mailbox_preview(sender_name);
    let topic_line = topic.map_or(String::new(), |topic| {
        format!("Topic: {}\n", mailbox_preview(topic))
    });
    format!(
        "[TermAl mailbox notification]\n\
         Mailbox `{mailbox_id}` has {unread_count} unread message(s). Latest inbound: #{sequence} from {sender_name}.\n\
         {topic_line}Read: `termal_read_mailbox`; acknowledge after processing."
    )
}

pub(crate) async fn send_mailbox_message(
    AxumPath(sender_session_id): AxumPath<String>,
    State(state): State<AppState>,
    Json(request): Json<SendMailboxApiRequest>,
) -> Result<(StatusCode, Json<MailboxAppendReceipt>), ApiError> {
    let test_request = request.test_request;
    let request = request.message;
    let custody = if let Some(test_request) = test_request {
        let app = state.clone();
        let sender = sender_session_id.clone();
        let key = request.idempotency_key.clone();
        run_blocking_api(move || {
            app.prepare_mailbox_test_request(&sender, &key, Some(&test_request))
        })
        .await?
    } else {
        None
    };
    if let Some(receipt) = state
        .replay_original_native_mailbox_send(
            &sender_session_id,
            &request,
            custody.as_ref().map(|captured| &captured.payload),
        )
        .await?
    {
        return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
    }
    let relay = if custody.is_some() {
        state
            .send_native_mailbox_relay_with_test_custody(
                &sender_session_id,
                &request,
                custody.as_ref(),
            )
            .await?
    } else {
        state
            .send_native_mailbox_relay(&sender_session_id, &request)
            .await?
    };
    if let Some(receipt) = relay {
        return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
    }
    if !matches!(
        mailbox_reference_handle(&request.target_session_id),
        Ok(None)
    ) {
        return Err(ApiError::not_found(
            "mailbox reference requires explicit resolution",
        ));
    }
    if let Some(target) = state.local_native_mailbox_target(&request.target_session_id)? {
        let app = state.clone();
        let native = sender_session_id.clone();
        let key = request.idempotency_key.clone();
        let retained_domain = run_blocking_api(move || {
            let creation = {
                let inner = app.inner.lock().expect("state mutex poisoned");
                federation_mailbox_root_locked(&inner, &native)?
                    .federation_native_creation_id
                    .clone()
            };
            app.mailbox_store
                .native_sender_has_domain_intent(&native, &creation, &key)
                .map_err(mailbox_api_error)
        })
        .await?;
        // A retained domain intent owns its key; a local spelling cannot
        // turn its retry into a new native append, including during an outage.
        if !retained_domain {
            let mut request = request;
            request.target_session_id = target;
            let receipt = run_blocking_api(move || {
                state.append_native_mailbox_message_with_test_custody(
                    &sender_session_id,
                    request,
                    NativeMailboxNamespace::Local,
                    custody,
                )
            })
            .await?;
            return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
        }
    }
    state
        .ensure_automatic_mailbox_participation(&sender_session_id, false)
        .await?;
    if state
        .federation_mailbox_actor_if_bound(&sender_session_id)?
        .is_some()
    {
        if custody.is_some() {
            return Err(ApiError::conflict(
                "producer_unsupported: typed test requests require native mailbox custody",
            ));
        }
        if request
            .class
            .as_deref()
            .is_some_and(|class| class != "routine")
        {
            return Err(ApiError::bad_request(
                "durable mailboxes currently support only class `routine`",
            ));
        }
        let receipt: MailboxAppendReceipt = state
            .federation_mailbox_operation(
                &sender_session_id,
                FederationMailboxOperation::Send {
                    target: request.target_session_id,
                    message: request.message,
                    key: request.idempotency_key,
                    topic: request.topic,
                    state_stamp: request.state_stamp,
                },
            )
            .await?;
        return Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())));
    }
    let receipt = run_blocking_api(move || {
        state.append_native_mailbox_message_with_test_custody(
            &sender_session_id,
            request,
            NativeMailboxNamespace::Standalone,
            custody,
        )
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(receipt.with_receipt_note())))
}

pub(crate) async fn submit_delegation_review_result(
    AxumPath(child_session_id): AxumPath<String>,
    State(state): State<AppState>,
    request: Result<Json<SubmitDelegationReviewResultRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<MailboxAppendReceipt>), ApiError> {
    let Json(request) =
        request.map_err(|rejection| api_json_rejection("delegation review result", rejection))?;
    let receipt =
        run_blocking_api(move || state.submit_delegation_review_result(&child_session_id, request))
            .await?;
    // No receipt line here: its only reader is the delegated child, and the
    // line's exact-read action is for root sessions.
    Ok((StatusCode::ACCEPTED, Json(receipt)))
}

#[cfg(test)]
pub(crate) async fn list_mailboxes(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
) -> Result<Json<Vec<MailboxSummary>>, ApiError> {
    Ok(Json(
        list_mailboxes_with_availability(&session_id, &state)
            .await?
            .mailboxes,
    ))
}

pub(crate) async fn list_mailboxes_api(
    AxumPath(session_id): AxumPath<String>,
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let listing = list_mailboxes_with_availability(&session_id, &state).await?;
    if query
        .get("includeRelayAvailability")
        .is_some_and(|value| value == "true")
    {
        return Ok(Json(listing).into_response());
    }
    let unavailable = listing.unavailable_relay_homes.len();
    let unavailable_domain = listing.unavailable_central_domain.is_some();
    let unavailable_prior = listing.unavailable_prior_domains.len();
    let mut response = Json(listing.mailboxes).into_response();
    if unavailable > 0 {
        response.headers_mut().insert(
            "x-termal-unavailable-relay-homes",
            unavailable
                .to_string()
                .parse()
                .map_err(|_| ApiError::internal("invalid relay availability header"))?,
        );
    }
    if unavailable_domain {
        response.headers_mut().insert(
            "x-termal-unavailable-central-domain",
            axum::http::HeaderValue::from_static("1"),
        );
    }
    if unavailable_prior > 0 {
        response.headers_mut().insert(
            "x-termal-unavailable-prior-domains",
            unavailable_prior
                .to_string()
                .parse()
                .map_err(|_| ApiError::internal("invalid prior domain availability header"))?,
        );
    }
    if unavailable > 0 || unavailable_domain || unavailable_prior > 0 {
        response.headers_mut().insert(
            "link",
            axum::http::HeaderValue::from_static(
                "<?includeRelayAvailability=true>; rel=\"mailbox-availability\"",
            ),
        );
    }
    Ok(response)
}

pub(crate) async fn list_mailboxes_with_availability(
    session_id: &str,
    state: &AppState,
) -> Result<MailboxRelayListing, ApiError> {
    let worker = state.clone();
    let native = session_id.to_owned();
    let mut local = run_blocking_api(move || {
        worker.ensure_mailbox_session_active(&native)?;
        worker
            .mailbox_store
            .list_for_session(&native)
            .map_err(mailbox_api_error)
    })
    .await?;
    let mut relays = state.list_native_mailbox_relays(session_id).await?;
    // Original native ownership is selected before any domain request. It is
    // separate history, never a fallback for a refused central operation.
    relays.mailboxes.append(&mut local);
    let participation = state
        .ensure_automatic_mailbox_participation(session_id, false)
        .await;
    relays.unavailable_prior_domains = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        let root = &inner.sessions[index];
        root.federation_retired_automatic_mailbox_bindings.iter().map(|binding| MailboxUnavailablePriorDomain {
            central: binding.central.clone(), participant_id: binding.participant_key(),
            reason: "automatic mailbox route superseded; original domain mail and issued receipts are retained but unavailable to the replacement identity",
        }).collect()
    };
    if let Err(error) = participation {
        let central = state
            .inner
            .lock()
            .expect("state mutex poisoned")
            .preferences
            .federation
            .central
            .clone()
            .ok_or_else(|| ApiError::conflict(FEDERATION_STALE_AUTHORITY))?;
        relays.unavailable_central_domain = Some(MailboxRelayUnavailableDomain {
            central,
            availability: "unavailable_unverified",
            status: error.status.as_u16(),
            error: error.message,
        });
        return Ok(relays);
    }
    let bound_central = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let binding = inner
            .find_session_index(session_id)
            .and_then(|index| inner.sessions[index].mailbox_binding());
        if binding.is_some() {
            federation_mailbox_root_locked(&inner, session_id)?;
        }
        binding.map(|binding| binding.central.clone())
    };
    if let Some(central) = bound_central {
        let domain: Result<Vec<MailboxSummary>, ApiError> = state
            .federation_mailbox_operation(session_id, FederationMailboxOperation::List)
            .await;
        match domain {
            Ok(mut summaries) => {
                summaries.append(&mut relays.mailboxes);
                relays.mailboxes = summaries;
            }
            Err(error) => {
                // A domain binding is not authority over separate relay history.
                // Preserve its refusal explicitly, with no standalone fallback,
                // invented domain summary or weakened domain authorization.
                relays.unavailable_central_domain = Some(MailboxRelayUnavailableDomain {
                    central,
                    availability: "unavailable_unverified",
                    status: error.status.as_u16(),
                    error: error.message,
                });
            }
        }
        return Ok(relays);
    }
    Ok(relays)
}

/// The most characters, after escaping, of a received mailbox id that an
/// error message repeats.
const MAILBOX_ID_ECHO_CHARS: usize = 96;

/// The received mailbox id as an error message shows it: quoted, with control
/// and format characters escaped, and cut on a whole escape sequence once the
/// shown text would exceed `MAILBOX_ID_ECHO_CHARS`, with the received length
/// in characters stated.
pub(crate) fn mailbox_id_echo(id: &str) -> String {
    let mut shown = String::new();
    let mut shown_chars = 0;
    for escaped in id.chars().map(char::escape_debug) {
        if shown_chars + escaped.len() > MAILBOX_ID_ECHO_CHARS {
            return format!("\"{shown}\"… ({} characters)", id.chars().count());
        }
        shown_chars += escaped.len();
        shown.extend(escaped);
    }
    format!("\"{shown}\"")
}

/// Decodes a relay locator as `MailboxRelayLocator::decode` does, and adds the
/// received value, escaped and bounded, to its refusal of a malformed one.
fn decode_mailbox_relay_locator(id: &str) -> Result<Option<MailboxRelayLocator>, ApiError> {
    MailboxRelayLocator::decode(id, false).map_err(|mut error| {
        error.message = format!("{}: mailboxId {}", error.message, mailbox_id_echo(id));
        error
    })
}

/// Refuses, before any lookup, a mailbox id other than the shape the store
/// mints: "mailbox-" followed by a canonical lowercase UUID. Relay locators
/// are decoded before this check. A malformed id would otherwise surface as
/// a bare "mailbox not found" that hides what was received. Every canonical
/// id passes, the nil UUID included, so its lookup result is unchanged.
fn require_canonical_mailbox_id(id: &str) -> Result<(), ApiError> {
    let canonical = id
        .strip_prefix("mailbox-")
        .is_some_and(|text| Uuid::parse_str(text).is_ok_and(|parsed| parsed.to_string() == text));
    if canonical {
        return Ok(());
    }
    Err(ApiError::bad_request(format!(
        "mailboxId {} is not a mailbox id: expected \"mailbox-\" followed by a lowercase UUID, exactly as the mailbox listing shows it",
        mailbox_id_echo(id)
    )))
}

pub(crate) async fn read_mailbox(
    AxumPath((session_id, mailbox_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<ReadMailboxRequest>,
) -> Result<Json<MailboxReadResponse>, ApiError> {
    if let Some(locator) = decode_mailbox_relay_locator(&mailbox_id)? {
        return state
            .read_native_mailbox_relay(&session_id, locator, request)
            .await
            .map(Json);
    }
    require_canonical_mailbox_id(&mailbox_id)?;
    let original = state
        .lookup_original_mailbox_resource(&session_id, &mailbox_id, false)
        .await?;
    if original != OriginalMailboxLookup::Member
        && state
            .federation_mailbox_actor_if_bound(&session_id)?
            .is_some()
    {
        return state
            .read_federation_mailbox(
                &session_id,
                mailbox_id.clone(),
                request.after_sequence,
                request.limit,
                request.issue_receipt,
                request.read_key,
            )
            .await
            .map(Json)
            .map_err(|error| {
                state.describe_mailbox_route_miss(error, "read", &session_id, &mailbox_id, original)
            });
    }
    if request.read_key.is_some() {
        return Err(ApiError::conflict(
            "readKey requires its original central mailbox binding; no local fallback",
        ));
    }
    let messages = run_blocking_api(move || {
        state.ensure_mailbox_session_active(&session_id)?;
        let turn = state.mailbox_coverage_turn(&session_id);
        let page = state
            .mailbox_store
            .read_range_with_issuance(
                &session_id,
                &mailbox_id,
                request.after_sequence,
                request.limit,
                request.issue_receipt,
            )
            .map_err(mailbox_api_error)?;
        if request.issue_receipt {
            state.observe_mailbox_coverage_read(&session_id, &mailbox_id, turn, &page);
        }
        Ok(page)
    })
    .await?;
    Ok(Json(messages))
}

pub(crate) async fn read_mailbox_message(
    AxumPath((session_id, message_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
) -> Result<Json<MailboxMessage>, ApiError> {
    if let Some(locator) = MailboxRelayLocator::decode(&message_id, true)? {
        // The relay read says itself when its remote home cannot answer.
        return state
            .read_native_mailbox_relay_message(&session_id, locator)
            .await
            .map(Json);
    }
    if state
        .lookup_original_mailbox_resource(&session_id, &message_id, true)
        .await?
        != OriginalMailboxLookup::Member
        && state
            .federation_mailbox_actor_if_bound(&session_id)?
            .is_some()
    {
        let mut message: MailboxMessage = state
            .federation_mailbox_operation(
                &session_id,
                FederationMailboxOperation::ReadMessage { message_id },
            )
            .await
            .map_err(mailbox_current_status_unavailable)?;
        // A domain message names its recipient by its domain principal; when
        // that recipient is a session on this host, its pause reason is ours
        // to show, as on the local path below.
        if message.current_status.is_some() {
            let target = message.target_session_id.clone();
            let reason = run_blocking_api(move || {
                Ok(state.local_queue_pause_reason_for_participant(&target))
            })
            .await?;
            if let Some(status) = message.current_status.as_mut() {
                status.recipient_queue_pause = reason;
            }
        }
        return Ok(Json(message));
    }
    let message = run_blocking_api(move || {
        state.ensure_mailbox_session_active(&session_id)?;
        let mut message = state
            .mailbox_store
            .read_message(&session_id, &message_id)
            .map_err(mailbox_api_error)?;
        if let Some(status) = message.current_status.as_mut() {
            status.recipient_queue_pause =
                state.local_queue_pause_reason(&message.target_session_id);
        }
        Ok(message)
    })
    .await?;
    Ok(Json(message))
}

pub(crate) async fn acknowledge_mailbox(
    AxumPath((session_id, mailbox_id)): AxumPath<(String, String)>,
    State(state): State<AppState>,
    Json(request): Json<AcknowledgeMailboxRequest>,
) -> Result<Json<MailboxSummary>, ApiError> {
    if let Some(locator) = decode_mailbox_relay_locator(&mailbox_id)? {
        return state
            .acknowledge_native_mailbox_relay(&session_id, locator, request)
            .await
            .map(Json);
    }
    require_canonical_mailbox_id(&mailbox_id)?;
    let original = state
        .lookup_original_mailbox_resource(&session_id, &mailbox_id, false)
        .await?;
    if original != OriginalMailboxLookup::Member
        && state
            .federation_mailbox_actor_if_bound(&session_id)?
            .is_some()
    {
        if request.no_continuation {
            return Err(ApiError::bad_request(
                "noContinuation is unavailable for central-domain mailboxes; acknowledge the receipt without it and keep the continuation",
            ));
        }
        let (Some(receipt), None, None) = (
            request.receipt,
            request.expected_processed_through,
            request.processed_through,
        ) else {
            return Err(ApiError::bad_request(
                "central domain acknowledgement requires only the unchanged issued receipt",
            ));
        };
        return state
            .federation_mailbox_operation(
                &session_id,
                FederationMailboxOperation::Acknowledge {
                    mailbox_id: mailbox_id.clone(),
                    receipt,
                },
            )
            .await
            .map(Json)
            .map_err(|error| {
                state.describe_mailbox_route_miss(
                    error,
                    "acknowledge",
                    &session_id,
                    &mailbox_id,
                    original,
                )
            });
    }
    let summary = run_blocking_api(move || {
        state.ensure_mailbox_session_active(&session_id)?;
        if request.no_continuation && request.receipt.is_none() {
            return Err(ApiError::bad_request(
                "noContinuation requires a receipt acknowledgement",
            ));
        }
        let turn = state.mailbox_coverage_turn(&session_id);
        match (
            request.receipt,
            request.expected_processed_through,
            request.processed_through,
        ) {
            (Some(receipt), None, None) => {
                let (summary, receipt_through) = state
                    .mailbox_store
                    .acknowledge_page_with_declaration(
                        &session_id,
                        &mailbox_id,
                        &receipt,
                        request
                            .no_continuation
                            .then(|| turn.as_ref().map_or(0, |t| t.generation)),
                    )
                    .map_err(mailbox_api_error)?;
                state.observe_mailbox_coverage_ack(
                    &session_id,
                    &mailbox_id,
                    turn,
                    &receipt,
                    receipt_through,
                    request.no_continuation,
                );
                let through = summary
                    .participants
                    .iter()
                    .find(|participant| participant.session_id == session_id)
                    .map(|participant| participant.processed_through)
                    .unwrap_or(0);
                if let Err(err) =
                    state.refresh_acknowledged_mailbox_wakeups(&session_id, &mailbox_id, through)
                {
                    eprintln!("mailbox> receipt committed but wake refresh failed: {err:#}");
                }
                Ok(summary)
            }
            (None, Some(expected), Some(through)) => state
                .acknowledge_mailbox_and_refresh_covered_wakeups(
                    &session_id,
                    &mailbox_id,
                    expected,
                    through,
                )
                .map_err(mailbox_api_error),
            _ => Err(ApiError::bad_request(
                "Supply receipt OR both expectedProcessedThrough and processedThrough",
            )),
        }
    })
    .await?;
    Ok(Json(summary))
}

pub(crate) fn mailbox_api_error(err: anyhow::Error) -> ApiError {
    if let Some(mailbox_error) = err.downcast_ref::<MailboxStoreError>() {
        if mailbox_error.writer_admission {
            return ApiError::from_status(
                StatusCode::SERVICE_UNAVAILABLE,
                mailbox_error.message.clone(),
            )
            .with_kind(ApiErrorKind::FederationMailboxWriterAdmission);
        }
        return match mailbox_error.kind {
            MailboxStoreErrorKind::Validation => {
                ApiError::bad_request(mailbox_error.message.clone())
            }
            MailboxStoreErrorKind::Conflict => ApiError::conflict(mailbox_error.message.clone()),
            MailboxStoreErrorKind::NotFound => ApiError::not_found(mailbox_error.message.clone()),
            MailboxStoreErrorKind::ParticipantRetiredDuringRead => {
                mailbox_participant_retired_during_read(false)
            }
            MailboxStoreErrorKind::Retryable => ApiError::from_status(
                StatusCode::SERVICE_UNAVAILABLE,
                mailbox_error.message.clone(),
            ),
            MailboxStoreErrorKind::Capacity => {
                ApiError::from_status(StatusCode::TOO_MANY_REQUESTS, mailbox_error.message.clone())
            }
        };
    }
    ApiError::internal(format!("mailbox operation failed: {err:#}"))
}

impl MailboxStore {
    #[cfg(test)]
    pub(crate) fn open(path: &FsPath) -> Result<Self> {
        Self::open_with_write_admission_timeout(path, MAILBOX_WRITER_ADMISSION_TIMEOUT)
    }

    #[cfg(test)]
    pub(crate) fn open_with_write_admission_timeout(
        path: &FsPath,
        write_admission_timeout: Duration,
    ) -> Result<Self> {
        let connection = open_sqlite_state_connection(path)?;
        ensure_sqlite_coordination_schema_for_path(&connection, path)?;
        Self::from_validated_connection(path, connection, write_admission_timeout)
    }

    pub(crate) fn from_validated_connection(
        path: &FsPath,
        connection: rusqlite::Connection,
        write_admission_timeout: Duration,
    ) -> Result<Self> {
        connection
            .execute_batch("PRAGMA foreign_keys = ON;")
            .with_context(|| {
                format!(
                    "failed to enable mailbox foreign keys for `{}`",
                    path.display()
                )
            })?;
        Ok(Self {
            path: path.to_path_buf(),
            coordination_store_id: mailbox_relay_store_id(&connection).ok(),
            native_route_misses: Mutex::default(),
            federation_reads: Mutex::new(FederationMailboxReadCache::default()),
            federation_read_intents: Mutex::new(HashMap::new()),
            connection: Mutex::new(Some(connection)),
            continuation_epoch: AtomicU64::new(0),
            write_lock: sqlite_state_write_lock(path),
            write_admission_timeout,
            dispatch_finalization: Arc::new(MailboxDispatchFinalization::default()),
            delegation_review_recovery_guard: Mutex::new(()),
            executor_reservations: Mutex::new(FederationExecutorReservationCache::default()),
            relay_live_queued: Mutex::new(HashSet::new()),
            relay_home_wake_refusals: MailboxRelayHomeWakeRefusals::default(),
            relay_home_rpc_failures: MailboxRelayHomeRpcFailures::default(),
            #[cfg(test)]
            before_native_wake: Mutex::new(None),
            #[cfg(test)]
            before_relay_association_authorize: Mutex::new(None),
            #[cfg(test)]
            before_relay_read_association: Mutex::new(None),
            #[cfg(test)]
            internal_writer_waiters: Mutex::new(0),
            #[cfg(test)]
            internal_writer_waiter_changed: Condvar::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn disabled_for_tests() -> Self {
        Self {
            path: PathBuf::new(),
            coordination_store_id: None,
            native_route_misses: Mutex::default(),
            federation_reads: Mutex::new(FederationMailboxReadCache::default()),
            federation_read_intents: Mutex::new(HashMap::new()),
            connection: Mutex::new(None),
            continuation_epoch: AtomicU64::new(0),
            write_lock: Arc::new(SqliteStateWriterAdmission::default()),
            write_admission_timeout: MAILBOX_WRITER_ADMISSION_TIMEOUT,
            dispatch_finalization: Arc::new(MailboxDispatchFinalization::default()),
            delegation_review_recovery_guard: Mutex::new(()),
            executor_reservations: Mutex::new(FederationExecutorReservationCache::default()),
            relay_live_queued: Mutex::new(HashSet::new()),
            relay_home_wake_refusals: MailboxRelayHomeWakeRefusals::default(),
            relay_home_rpc_failures: MailboxRelayHomeRpcFailures::default(),
            before_native_wake: Mutex::new(None),
            before_relay_association_authorize: Mutex::new(None),
            before_relay_read_association: Mutex::new(None),
            internal_writer_waiters: Mutex::new(0),
            internal_writer_waiter_changed: Condvar::new(),
        }
    }

    pub(crate) fn lock_writer(&self, operation: &str) -> Result<SqliteStateWriterGuard<'_>> {
        self.lock_writer_with_budget(operation, self.write_admission_timeout)
    }

    pub(crate) fn lock_writer_with_budget(
        &self,
        operation: &str,
        budget: Duration,
    ) -> Result<SqliteStateWriterGuard<'_>> {
        lock_sqlite_state_writer_for(&self.write_lock, self.write_admission_timeout.min(budget))
            .ok_or_else(|| {
                anyhow::Error::new(MailboxStoreError {
                    kind: MailboxStoreErrorKind::Retryable,
                    writer_admission: true,
                    message: format!(
                        "mailbox storage is temporarily busy while {operation}; no mailbox write \
                         was committed by this operation, so retry the same request"
                    ),
                })
            })
    }

    pub(crate) fn append_delegation_review_result(
        &self,
        input: &MailboxAppendInput,
    ) -> Result<MailboxAppendResult> {
        let _recovery_guard = self
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        self.append_with_delivery_policy_inner(input, None, None, || Ok(()), |_, _| Ok(()), true)
    }

    pub(crate) fn read_delegation_review_result_for_recovery(
        &self,
        sender_session_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<MailboxIdempotencyRecord>> {
        let _recovery_guard = self
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        self.read_idempotent_message(sender_session_id, idempotency_key)
    }

    fn lock_internal_writer(&self) -> SqliteStateWriterGuard<'_> {
        // Request-owned append/ack paths have a bounded admission deadline so
        // they can return a retryable 503. These lifecycle writes run after a
        // durable commit or runtime acceptance and have no caller that can
        // safely retry them, so wait for the short in-process transaction
        // boundary instead of silently abandoning the state transition.
        #[cfg(test)]
        {
            let mut waiters = self
                .internal_writer_waiters
                .lock()
                .expect("mailbox internal writer waiter mutex poisoned");
            *waiters += 1;
            self.internal_writer_waiter_changed.notify_all();
        }
        let guard = lock_sqlite_state_writer(&self.write_lock);
        #[cfg(test)]
        {
            let mut waiters = self
                .internal_writer_waiters
                .lock()
                .expect("mailbox internal writer waiter mutex poisoned");
            *waiters -= 1;
            self.internal_writer_waiter_changed.notify_all();
        }
        guard
    }

    fn register_pending_dispatch_outcome(&self, message_id: &str) {
        self.dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned")
            .pending_message_ids
            .insert(message_id.to_owned());
    }

    fn finish_pending_dispatch_outcome(&self, message_id: &str) {
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned");
        state.pending_message_ids.remove(message_id);
        self.dispatch_finalization.changed.notify_all();
    }

    pub(crate) fn wait_for_final_dispatch_outcome(&self, message_id: &str) -> Result<String> {
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned");
        if state.pending_message_ids.contains(message_id) {
            #[cfg(test)]
            {
                *state
                    .waiters_by_message_id
                    .entry(message_id.to_owned())
                    .or_default() += 1;
                self.dispatch_finalization.changed.notify_all();
            }
            let deadline = std::time::Instant::now() + self.write_admission_timeout;
            while state.pending_message_ids.contains(message_id) {
                let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now())
                else {
                    #[cfg(test)]
                    decrement_dispatch_waiter(&mut state, message_id);
                    return Err(mailbox_store_error(
                        MailboxStoreErrorKind::Retryable,
                        "mailbox dispatch outcome is still finalizing; the original mailbox append \
                         is durable and replaying the same idempotency key is safe",
                    ));
                };
                let (next_state, timeout) = self
                    .dispatch_finalization
                    .changed
                    .wait_timeout(state, remaining)
                    .expect("mailbox dispatch finalization mutex poisoned");
                state = next_state;
                if timeout.timed_out() && state.pending_message_ids.contains(message_id) {
                    #[cfg(test)]
                    decrement_dispatch_waiter(&mut state, message_id);
                    return Err(mailbox_store_error(
                        MailboxStoreErrorKind::Retryable,
                        "mailbox dispatch outcome is still finalizing; the original mailbox append \
                         is durable and replaying the same idempotency key is safe",
                    ));
                }
            }
            #[cfg(test)]
            decrement_dispatch_waiter(&mut state, message_id);
        }
        drop(state);

        let connection = self.connection()?;
        let dispatch_outcome = connection
            .query_row(
                "SELECT dispatch_outcome
                 FROM mailbox_messages
                 WHERE id = ?1",
                rusqlite::params![message_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => {
                    anyhow!("mailbox message `{message_id}` disappeared during dispatch")
                }
                other => {
                    anyhow!(other).context("failed to read finalized mailbox dispatch outcome")
                }
            })?;
        Ok(dispatch_outcome.unwrap_or_else(|| "durableButNotWoken".to_owned()))
    }

    #[cfg(test)]
    fn wait_for_dispatch_outcome_waiter(&self, message_id: &str) {
        let deadline = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        let mut state = self
            .dispatch_finalization
            .state
            .lock()
            .expect("mailbox dispatch finalization mutex poisoned");
        while state
            .waiters_by_message_id
            .get(message_id)
            .copied()
            .unwrap_or(0)
            == 0
        {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("duplicate append did not reach the finalization wait boundary");
            let (next_state, timeout) = self
                .dispatch_finalization
                .changed
                .wait_timeout(state, remaining)
                .expect("mailbox dispatch finalization mutex poisoned");
            state = next_state;
            assert!(
                !timeout.timed_out(),
                "duplicate append did not reach the finalization wait boundary"
            );
        }
    }

    #[cfg(test)]
    fn wait_for_internal_writer_waiter(&self) {
        let deadline = std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
        let mut waiters = self
            .internal_writer_waiters
            .lock()
            .expect("mailbox internal writer waiter mutex poisoned");
        while *waiters == 0 {
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("lifecycle writer did not reach the shared writer boundary");
            let (next_waiters, timeout) = self
                .internal_writer_waiter_changed
                .wait_timeout(waiters, remaining)
                .expect("mailbox internal writer waiter mutex poisoned");
            waiters = next_waiters;
            assert!(
                !timeout.timed_out(),
                "lifecycle writer did not reach the shared writer boundary"
            );
        }
    }

    pub(crate) fn connection_if_enabled(&self) -> Option<MailboxConnectionGuard<'_>> {
        let guard = self
            .connection
            .lock()
            .expect("mailbox connection mutex poisoned");
        guard.is_some().then_some(MailboxConnectionGuard { guard })
    }

    pub(crate) fn connection(&self) -> Result<MailboxConnectionGuard<'_>> {
        self.connection_if_enabled()
            .ok_or_else(|| anyhow!("mailbox storage is disabled in this test state"))
    }

    pub(crate) fn read_idempotent_message(
        &self,
        sender_session_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<MailboxIdempotencyRecord>> {
        let connection = self.connection()?;
        mailbox_message_for_idempotency_key(&connection, sender_session_id, idempotency_key)
    }

    #[cfg(test)]
    pub(crate) fn append(&self, input: &MailboxAppendInput) -> Result<MailboxAppendResult> {
        self.append_authorized(input, || Ok(()))
    }

    #[cfg(test)]
    pub(crate) fn append_authorized<G>(
        &self,
        input: &MailboxAppendInput,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery(input, None, authorize)
    }

    #[cfg(test)]
    pub(crate) fn append_with_delivery<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery_and_relay(input, delivery, None, authorize)
    }

    #[cfg(test)]
    fn append_with_delivery_and_relay<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery_policy(input, delivery, relay, authorize, |_, _| Ok(()))
    }

    pub(crate) fn append_with_delivery_policy<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_delivery_policy_inner(
            input,
            delivery,
            relay,
            authorize,
            after_authorize,
            false,
        )
    }

    pub(crate) fn append_with_delivery_policy_inner<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
        internal_review: bool,
    ) -> Result<MailboxAppendResult> {
        self.append_with_test_request_custody_inner(
            input,
            delivery,
            relay,
            authorize,
            after_authorize,
            internal_review,
            relay.and_then(|(append, _)| append.test_request.as_ref()),
            None,
        )
    }

    pub(crate) fn append_with_test_request_custody<G>(
        &self,
        input: &MailboxAppendInput,
        payload: Option<&MailboxTestPayload>,
        scope: Option<&MailboxTestSenderScope>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
    ) -> Result<MailboxAppendResult> {
        self.append_with_test_request_custody_inner(
            input,
            None,
            None,
            authorize,
            after_authorize,
            false,
            payload,
            scope,
        )
    }

    fn append_with_test_request_custody_inner<G>(
        &self,
        input: &MailboxAppendInput,
        delivery: Option<&FederationDelivery>,
        relay: Option<(&MailboxRelayAppend, &FederationPeerSnapshot)>,
        authorize: impl FnOnce() -> Result<G>,
        after_authorize: impl FnOnce(&rusqlite::Transaction<'_>, &G) -> Result<()>,
        internal_review: bool,
        test_request: Option<&MailboxTestPayload>,
        test_request_scope: Option<&MailboxTestSenderScope>,
    ) -> Result<MailboxAppendResult> {
        if test_request.is_none() && test_request_scope.is_some() {
            return Err(relay_store_error(
                "sender scope has no retained test request",
            ));
        }
        if let Some(scope) = test_request_scope {
            validate_mailbox_test_sender_scope(scope)
                .map_err(|error| relay_store_error(&error.message))?;
        }
        if let Some(payload) = test_request {
            validate_mailbox_test_payload(payload)
                .map_err(|error| relay_store_error(&error.message))?;
            if payload.request_send_key != input.idempotency_key {
                return Err(relay_store_error(
                    "test-request custody belongs to another send key",
                ));
            }
        }
        if internal_review {
            validate_mailbox_append_shape(input)?;
        } else {
            validate_mailbox_append_input(input)?;
        }
        if let Some((relay, _)) = relay {
            if relay
                .input()
                .map_err(|error| relay_store_error(&error.message))?
                != *input
            {
                return Err(relay_store_error("native relay append input changed"));
            }
        }
        let write_guard = if delivery.is_some() || relay.is_some() {
            self.lock_writer_with_budget("waiting to begin mailbox append", Duration::from_secs(2))?
        } else {
            self.lock_writer("waiting to begin mailbox append")?
        };
        let mut connection = self.connection()?;
        let transaction = begin_mailbox_write(&mut connection, "beginning mailbox append")?;
        if relay.is_none()
            && native_sender_has_relay_intent(
                &transaction,
                &input.sender_session_id,
                &input.idempotency_key,
            )?
        {
            return Err(relay_store_error(
                "idempotency key belongs to a native relay send; no standalone fallback",
            ));
        }
        if let Some((relay, _)) = relay {
            check_mailbox_relay_home(&transaction, relay)?;
        }
        if let Some(delivery) = delivery {
            federation_delivery_check_central(&transaction, delivery)?;
        }

        if let Some(existing) = mailbox_message_for_idempotency_key(
            &transaction,
            &input.sender_session_id,
            &input.idempotency_key,
        )? {
            if existing.target_session_id != input.target_session_id
                || existing.test_request.as_ref() != test_request
                || existing.test_request_scope.as_ref() != test_request_scope
                || existing.body != input.body
                || existing.topic != input.topic
                || existing.state_stamp != input.state_stamp
            {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    format!(
                        "idempotency key `{}` was already used for a different mailbox message",
                        input.idempotency_key
                    ),
                ));
            }
            let sender_processed_through = mailbox_processed_through(
                &transaction,
                &existing.mailbox_id,
                &input.sender_session_id,
            )?;
            if let Some(delivery) = delivery {
                federation_delivery_commit_central(
                    &transaction,
                    delivery,
                    &existing.message_id,
                    existing.sequence,
                )?;
            }
            if let Some((relay, peer)) = relay {
                commit_mailbox_relay_append(
                    &transaction,
                    relay,
                    peer,
                    &existing.mailbox_id,
                    &existing.message_id,
                    existing.sequence,
                    existing.unread_depth_at_append,
                )?;
            }
            let authority = authorize()?;
            // A retry cannot revoke a wake authorized by the original append.
            transaction.commit().map_err(|err| {
                mailbox_sqlite_write_error("finishing duplicate mailbox lookup", err)
            })?;
            // Lock order: a duplicate may wait on dispatch finalization only after
            // releasing both SQLite resources and the shared writer-admission guard.
            drop(authority);
            drop(connection);
            drop(write_guard);
            let notification_disposition = match existing.dispatch_outcome {
                // Domain receipts describe commitment, not the later wake.
                _ if delivery.is_some() || relay.is_some() => "durableButNotWoken".to_owned(),
                Some(dispatch_outcome) => dispatch_outcome,
                None => self.wait_for_final_dispatch_outcome(&existing.message_id)?,
            };
            return Ok(MailboxAppendResult {
                receipt: MailboxAppendReceipt {
                    notification_cause: None,
                    mailbox_id: existing.mailbox_id,
                    message_id: existing.message_id,
                    sequence: existing.sequence,
                    unread_depth: existing.unread_depth_at_append,
                    notification_disposition,
                    duplicate: true,
                    sender_processed_through,
                    sender_cursor_advanced: false,
                    receipt_note: None,
                },
                finalization: None,
            });
        }

        let now = chrono::Utc::now().to_rfc3339();
        let participant_key =
            mailbox_participant_key(&input.sender_session_id, &input.target_session_id);
        let mailbox_id = match transaction.query_row(
            "SELECT id FROM mailboxes WHERE participant_key = ?1",
            rusqlite::params![&participant_key],
            |row| row.get::<_, String>(0),
        ) {
            Ok(id) => id,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                let id = format!("mailbox-{}", Uuid::new_v4());
                transaction
                    .execute(
                        "INSERT INTO mailboxes(id, participant_key, created_at, next_sequence)
                         VALUES(?1, ?2, ?3, 1)",
                        rusqlite::params![&id, &participant_key, &now],
                    )
                    .context("failed to create mailbox")?;
                id
            }
            Err(err) => return Err(err).context("failed to find mailbox"),
        };

        upsert_mailbox_participant(
            &transaction,
            &mailbox_id,
            &input.sender_session_id,
            &input.sender_name,
            &now,
            internal_review,
        )?;
        upsert_mailbox_participant(
            &transaction,
            &mailbox_id,
            &input.target_session_id,
            &input.target_name,
            &now,
            internal_review,
        )?;

        let sequence = transaction
            .query_row(
                "UPDATE mailboxes
                 SET next_sequence = next_sequence + 1
                 WHERE id = ?1
                 RETURNING next_sequence - 1",
                rusqlite::params![&mailbox_id],
                |row| row.get::<_, u64>(0),
            )
            .context("failed to allocate mailbox sequence")?;
        let message_id = format!("mailbox-message-{}", Uuid::new_v4());
        let notification_disposition = "durableButNotWoken";
        let processed_through = transaction
            .query_row(
                "SELECT processed_through
                 FROM mailbox_participants
                 WHERE mailbox_id = ?1 AND session_id = ?2 AND left_at IS NULL",
                rusqlite::params![&mailbox_id, &input.target_session_id],
                |row| row.get::<_, u64>(0),
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "target session is a departed mailbox participant",
                ),
                other => anyhow!(other).context("failed to read target mailbox cursor"),
            })?;
        let unread_depth = transaction
            .query_row(
                "SELECT COUNT(*) + 1
                 FROM mailbox_messages
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence > ?3
                   AND (topic IS NULL OR topic NOT GLOB 'delegation-review-*')",
                rusqlite::params![&mailbox_id, &input.target_session_id, processed_through],
                |row| row.get::<_, u64>(0),
            )
            .context("failed to count inbound unread mailbox messages")?;
        transaction
            .execute(
                "INSERT INTO mailbox_messages(
                   id, mailbox_id, sequence, sender_session_id, sender_name,
                   target_session_id, target_name, created_at, class, topic,
                   state_stamp, body, idempotency_key, unread_depth_at_append,
                   notification_disposition, dispatch_outcome, test_request_json, test_request_scope_json
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'routine', ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, ?16)",
                rusqlite::params![
                    &message_id,
                    &mailbox_id,
                    sequence,
                    &input.sender_session_id,
                    &input.sender_name,
                    &input.target_session_id,
                    &input.target_name,
                    &now,
                    &input.topic,
                    &input.state_stamp,
                    &input.body,
                    &input.idempotency_key,
                    unread_depth,
                    notification_disposition,
                    test_request.map(serde_json::to_string).transpose()?,
                    test_request_scope.map(serde_json::to_string).transpose()?,
                ],
            )
            .context("failed to append mailbox message")?;
        if let Some(payload) = test_request {
            if payload.requester.native_session_id == input.sender_session_id
                && payload.request_send_key == input.idempotency_key
                && payload.requester.store_id == mailbox_relay_store_id(&transaction)?
            {
                create_causal_pending(
                    &transaction,
                    false,
                    &input.sender_session_id,
                    &input.idempotency_key,
                )?;
            }
        }
        // A participant cannot be "unread" on a message it wrote itself, so
        // the sender's cursor follows its own append — otherwise
        // `unreadCount` (which already excludes own sends) and
        // `processedThrough` (which previously only moved on an explicit ack)
        // disagree, and the natural "ack the sequence I last participated in"
        // call fails CAS with a spurious 409.
        //
        // The `processed_through = sequence - 1` guard is the entire safety
        // property: sequences are dense per mailbox, so the sender's cursor
        // may only follow its own message when it was ALREADY caught up to
        // the message immediately before it. If any peer message is still
        // unread below this one, the guard fails, the cursor stays put, and
        // that peer message cannot be silently consumed by an unrelated send.
        let sender_cursor_advanced = transaction
            .execute(
                "UPDATE mailbox_participants
                 SET processed_through = ?3
                 WHERE mailbox_id = ?1
                   AND session_id = ?2
                   AND left_at IS NULL
                   AND processed_through = ?3 - 1",
                rusqlite::params![&mailbox_id, &input.sender_session_id, sequence],
            )
            .context("failed to advance sender mailbox cursor")?
            == 1;
        // Prepare the receipt in the append transaction: no fallible cursor
        // lookup after commit, and no claim that this snapshot fences later sends.
        let sender_processed_through =
            mailbox_processed_through(&transaction, &mailbox_id, &input.sender_session_id)?;
        if let Some(delivery) = delivery {
            federation_delivery_commit_central(&transaction, delivery, &message_id, sequence)?;
            #[cfg(test)]
            federation_delivery_test_cut("beforeCentralCommit");
        }
        if let Some((relay, peer)) = relay {
            commit_mailbox_relay_append(
                &transaction,
                relay,
                peer,
                &mailbox_id,
                &message_id,
                sequence,
                unread_depth,
            )?;
        }
        let authority = authorize()?;
        after_authorize(&transaction, &authority)?;
        self.register_pending_dispatch_outcome(&message_id);
        let finalization = MailboxDispatchFinalizationGuard {
            dispatch_finalization: self.dispatch_finalization.clone(),
            message_id: message_id.clone(),
        };
        if let Err(err) = transaction.commit() {
            return Err(mailbox_sqlite_write_error("committing mailbox append", err));
        }
        self.continuation_epoch.fetch_add(1, Ordering::SeqCst);
        drop(authority);
        drop(write_guard);

        Ok(MailboxAppendResult {
            receipt: MailboxAppendReceipt {
                notification_cause: None,
                mailbox_id,
                message_id,
                sequence,
                unread_depth,
                notification_disposition: notification_disposition.to_owned(),
                duplicate: false,
                sender_processed_through,
                sender_cursor_advanced,
                receipt_note: None,
            },
            finalization: Some(finalization),
        })
    }

    pub(crate) fn record_initial_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        self.record_initial_dispatch_outcome_advancing(message_id, dispatch_outcome, true)
    }

    /// Records the receipt's immutable `dispatch_outcome` only, leaving the
    /// row's wake lifecycle state `durableButNotWoken`, so the never-woken
    /// recovery still covers it: a wake held before hand-off is not woken,
    /// whatever its receipt names as the hold's reason.
    pub(crate) fn record_held_dispatch_outcome(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        self.record_initial_dispatch_outcome_advancing(message_id, dispatch_outcome, false)
    }

    fn record_initial_dispatch_outcome_advancing(
        &self,
        message_id: &str,
        dispatch_outcome: &str,
        advance_state: bool,
    ) -> Result<MailboxDispatchOutcomeRecord> {
        let result = (|| {
            let _write_guard = self.lock_internal_writer();
            let mut connection = self.connection()?;
            let transaction = begin_mailbox_write(
                &mut connection,
                "beginning initial mailbox dispatch outcome update",
            )?;
            let outcome_updated = transaction
                .execute(
                    "UPDATE mailbox_messages
                     SET dispatch_outcome = ?2
                     WHERE id = ?1
                       AND dispatch_outcome IS NULL",
                    rusqlite::params![message_id, dispatch_outcome],
                )
                .context("failed to record initial mailbox dispatch outcome")?;
            if outcome_updated == 0 {
                let existing_outcome = transaction
                    .query_row(
                        "SELECT dispatch_outcome
                         FROM mailbox_messages
                         WHERE id = ?1",
                        rusqlite::params![message_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .map_err(|err| match err {
                        rusqlite::Error::QueryReturnedNoRows => {
                            anyhow!("mailbox message `{message_id}` does not exist")
                        }
                        other => anyhow!(other).context("failed to read finalized mailbox outcome"),
                    })?
                    .context("finalized mailbox outcome should not be NULL")?;
                transaction.commit().map_err(|err| {
                    mailbox_sqlite_write_error(
                        "committing duplicate mailbox dispatch finalization",
                        err,
                    )
                })?;
                return Ok(MailboxDispatchOutcomeRecord::AlreadyFinalized {
                    dispatch_outcome: existing_outcome,
                });
            }
            let state_advanced = if advance_state {
                transaction
                    .execute(
                        "UPDATE mailbox_messages
                         SET notification_disposition = ?2
                         WHERE id = ?1
                           AND notification_disposition = 'durableButNotWoken'",
                        rusqlite::params![message_id, dispatch_outcome],
                    )
                    .context("failed to advance initial mailbox notification state")?
            } else {
                0
            };
            transaction.commit().map_err(|err| {
                mailbox_sqlite_write_error(
                    "committing initial mailbox dispatch outcome update",
                    err,
                )
            })?;
            Ok(MailboxDispatchOutcomeRecord::Recorded {
                state_advanced: state_advanced > 0,
            })
        })();
        // Finalizers persist while holding the writer boundary, release it when the
        // closure returns, and only then wake duplicate-receipt waiters.
        self.finish_pending_dispatch_outcome(message_id);
        result
    }

    #[cfg(test)]
    pub(crate) fn set_notification_state(
        &self,
        message_id: &str,
        notification_state: &str,
    ) -> Result<()> {
        let _write_guard = self.lock_writer("updating mailbox notification state")?;
        let connection = self.connection()?;
        let updated = connection
            .execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = ?2
                 WHERE id = ?1",
                rusqlite::params![message_id, notification_state],
            )
            .context("failed to update mailbox notification state")?;
        if updated == 0 {
            bail!("mailbox message `{message_id}` does not exist");
        }
        Ok(())
    }

    pub(crate) fn mark_notifications_delivered_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
    ) -> Result<usize> {
        let _write_guard = self.lock_internal_writer();
        let connection = self.connection()?;
        let first =
            MailboxRelayWakeSegment::local(&connection, session_id, mailbox_id, through_sequence)?
                .first_covered(through_sequence);
        let updated = connection
            .execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'deliveredToIdleSession'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence BETWEEN ?4 AND ?3
                   AND notification_disposition != 'deliveredToIdleSession'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            )
            .context("failed to mark mailbox notifications delivered")?;
        Ok(updated)
    }

    fn mark_notifications_recovered_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
        recovery: MailboxWakeupRecovery,
    ) -> Result<usize> {
        // Reactivation is initiated by HTTP/MCP mailbox requests. Use the
        // bounded request admission path so contention returns the existing
        // retryable 503 instead of pinning a request thread indefinitely.
        let _write_guard = self.lock_writer("reactivating a mailbox participant")?;
        let connection = self.connection()?;
        let first =
            MailboxRelayWakeSegment::local(&connection, session_id, mailbox_id, through_sequence)?
                .first_covered(through_sequence);
        let updated = match recovery {
            MailboxWakeupRecovery::NeverWoken => connection.execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'recoveredWake'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence BETWEEN ?4 AND ?3
                   AND notification_disposition = 'durableButNotWoken'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            ),
            MailboxWakeupRecovery::AllUnreadAfterBoot => connection.execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'recoveredWake'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND EXISTS (
                     SELECT 1
                     FROM mailbox_participants participant
                     WHERE participant.mailbox_id = mailbox_messages.mailbox_id
                       AND participant.session_id = mailbox_messages.target_session_id
                       AND participant.left_at IS NULL
                       AND mailbox_messages.sequence > participant.processed_through
                   )
                   AND sequence BETWEEN ?4 AND ?3
                   AND notification_disposition != 'recoveredWake'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            ),
        }
        .with_context(|| {
            format!("failed to mark mailbox notifications recovered during {recovery:?}")
        })?;
        Ok(updated)
    }

    /// Marks only the delivered boundary owned by the turn that actually
    /// failed. This is deliberately not a session-wide recovery scan: a newer
    /// accepted mailbox turn may already exist on the same session.
    fn mark_failed_delivery_recovered_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
    ) -> Result<usize> {
        let _write_guard = self.lock_writer("recovering a failed mailbox delivery")?;
        let connection = self.connection()?;
        let first =
            MailboxRelayWakeSegment::local(&connection, session_id, mailbox_id, through_sequence)?
                .first_covered(through_sequence);
        connection
            .execute(
                "UPDATE mailbox_messages
                 SET notification_disposition = 'recoveredWake'
                 WHERE mailbox_id = ?1
                   AND target_session_id = ?2
                   AND sequence BETWEEN ?4 AND ?3
                   AND sequence > COALESCE((
                     SELECT processed_through
                     FROM mailbox_participants
                     WHERE mailbox_id = ?1
                       AND session_id = ?2
                       AND left_at IS NULL
                   ), 0)
                   AND notification_disposition = 'deliveredToIdleSession'",
                rusqlite::params![mailbox_id, session_id, through_sequence, first],
            )
            .context("failed to mark the failed mailbox delivery recovered")
    }

    pub(crate) fn mark_session_left(&self, session_id: &str) -> Result<()> {
        let _write_guard = self.lock_internal_writer();
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(());
        };
        connection
            .execute(
                "UPDATE mailbox_participants
                 SET left_at = COALESCE(left_at, ?2)
                 WHERE session_id = ?1",
                rusqlite::params![session_id, chrono::Utc::now().to_rfc3339()],
            )
            .context("failed to mark deleted mailbox participant as left")?;
        Ok(())
    }

    #[cfg(test)]
    fn reactivate_session(&self, session_id: &str) -> Result<usize> {
        self.reactivate_session_rows(session_id)
            .map(|rows| rows.len())
    }

    /// Clears stale departure markers and returns exactly the rows changed so
    /// a concurrent eligibility failure can restore only those markers.
    pub(crate) fn reactivate_session_rows(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, String)>> {
        let has_departed_rows = {
            let Some(connection) = self.connection_if_enabled() else {
                return Ok(Vec::new());
            };
            connection
                .query_row(
                    "SELECT EXISTS(
                       SELECT 1
                       FROM mailbox_participants
                       WHERE session_id = ?1
                         AND left_at IS NOT NULL
                     )",
                    rusqlite::params![session_id],
                    |row| row.get::<_, bool>(0),
                )
                .context("failed to inspect stale mailbox participant rows")?
        };
        if !has_departed_rows {
            return Ok(Vec::new());
        }

        // Reactivation is initiated by HTTP/MCP mailbox requests. Use the
        // bounded request admission path so contention returns the existing
        // retryable 503 instead of pinning a request thread indefinitely.
        let _write_guard = self.lock_writer("reactivating a mailbox participant")?;
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        let departed_rows = {
            let mut statement = connection
                .prepare(
                    "SELECT mailbox_id, left_at
                     FROM mailbox_participants
                     WHERE session_id = ?1
                       AND left_at IS NOT NULL",
                )
                .context("failed to prepare stale mailbox participant lookup")?;
            statement
                .query_map(rusqlite::params![session_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .context("failed to inspect stale mailbox participant rows")?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("failed to read stale mailbox participant rows")?
        };
        connection
            .execute(
                "UPDATE mailbox_participants
                 SET left_at = NULL
                 WHERE session_id = ?1
                   AND left_at IS NOT NULL",
                rusqlite::params![session_id],
            )
            .context("failed to reactivate stale mailbox participant rows")?;
        Ok(departed_rows)
    }

    /// Restores only participant rows cleared by one reactivation attempt.
    fn restore_reactivated_session_rows(
        &self,
        session_id: &str,
        rows: &[(String, String)],
    ) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let _write_guard = self.lock_writer("restoring mailbox participant markers")?;
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(());
        };
        for (mailbox_id, left_at) in rows {
            connection
                .execute(
                    "UPDATE mailbox_participants
                     SET left_at = ?3
                     WHERE mailbox_id = ?1
                       AND session_id = ?2
                       AND left_at IS NULL",
                    rusqlite::params![mailbox_id, session_id, left_at],
                )
                .with_context(|| {
                    format!(
                        "failed to restore mailbox participant marker for `{session_id}` in `{mailbox_id}`"
                    )
                })?;
        }
        Ok(())
    }

    pub(crate) fn list_for_session(&self, session_id: &str) -> Result<Vec<MailboxSummary>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        mailbox_summaries_for_session(&connection, session_id)
    }

    pub(crate) fn unread_wakeup_for_mailbox(
        &self,
        session_id: &str,
        mailbox_id: &str,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        self.unread_wakeup_before_next_typed(session_id, mailbox_id, None)
    }

    fn unread_wakeup_before_next_typed(
        &self,
        session_id: &str,
        mailbox_id: &str,
        head: Option<u64>,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(None);
        };
        let result = connection.query_row(
            "SELECT message.id, message.sequence,
                    (
                      SELECT COUNT(*)
                      FROM mailbox_messages unread
                      WHERE unread.mailbox_id = mine.mailbox_id
                        AND unread.target_session_id = ?1
                        AND unread.sequence > mine.processed_through
                        AND COALESCE(unread.topic, '') NOT GLOB ?3
                    ),
                    message.sender_session_id, message.sender_name, message.topic
             FROM mailbox_participants mine
             JOIN mailbox_messages message
               ON message.mailbox_id = mine.mailbox_id
              AND message.sequence = (
                SELECT MAX(candidate.sequence)
                FROM mailbox_messages candidate
                WHERE candidate.mailbox_id = mine.mailbox_id
                  AND candidate.sequence > mine.processed_through
                  AND candidate.target_session_id = ?1
                  AND COALESCE(candidate.topic, '') NOT GLOB ?3
                  AND (?4 IS NULL OR NOT EXISTS (
                    SELECT 1 FROM mailbox_messages barrier
                    WHERE barrier.mailbox_id = candidate.mailbox_id AND barrier.target_session_id = ?1
                      AND barrier.test_request_json IS NOT NULL
                      AND barrier.sequence > ?4 AND barrier.sequence <= candidate.sequence))
              )
             WHERE mine.session_id = ?1
               AND mine.mailbox_id = ?2
               AND mine.left_at IS NULL",
            rusqlite::params![
                session_id,
                mailbox_id,
                DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN, head
            ],
            |row| {
                Ok(MailboxUnreadWakeup {
                    typed_test_request: false,
                    mailbox_id: mailbox_id.to_owned(),
                    message_id: row.get(0)?,
                    sequence: row.get(1)?,
                    unread_count: row.get(2)?,
                    sender_session_id: row.get(3)?,
                    sender_name: row.get(4)?,
                    topic: row.get(5)?,
                })
            },
        );
        match result {
            Ok(wakeup) => Ok(Some(wakeup)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(anyhow!(err).context("failed to query current mailbox wake-up")),
        }
    }

    /// Reconstructs only the unread wake covered by one failed delivery.
    /// Newer mailbox rows must not be folded into this recovery because they
    /// may already belong to a successor active or queued turn.
    pub(crate) fn unread_wakeup_for_mailbox_through(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        self.failed_mailbox_wakeup(session_id, mailbox_id, through_sequence, false)
    }

    fn failed_mailbox_wakeup(
        &self,
        session_id: &str,
        mailbox_id: &str,
        through_sequence: u64,
        retry_exact_typed: bool,
    ) -> Result<Option<MailboxUnreadWakeup>> {
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(None);
        };
        let result = connection.query_row(
            "SELECT message.id, message.sequence,
                    (
                      SELECT COUNT(*)
                      FROM mailbox_messages unread
                      WHERE unread.mailbox_id = mine.mailbox_id
                        AND unread.target_session_id = ?1
                        AND unread.sequence > mine.processed_through
                        AND unread.sequence <= ?3
                        AND COALESCE(unread.topic, '') NOT GLOB ?4
                    ),
                    message.sender_session_id, message.sender_name, message.topic,
                    message.test_request_json IS NOT NULL
             FROM mailbox_participants mine
             JOIN mailbox_messages message
               ON message.mailbox_id = mine.mailbox_id
              AND message.sequence = (
                SELECT MAX(candidate.sequence)
                FROM mailbox_messages candidate
                WHERE candidate.mailbox_id = mine.mailbox_id
                  AND ((?5=0 AND candidate.sequence > mine.processed_through)
                       OR (?5=1 AND candidate.sequence=?3 AND candidate.test_request_json IS NOT NULL))
                  AND candidate.sequence <= ?3
                  AND candidate.target_session_id = ?1
                  AND COALESCE(candidate.topic, '') NOT GLOB ?4
              )
             WHERE mine.session_id = ?1
               AND mine.mailbox_id = ?2
               AND mine.left_at IS NULL",
            rusqlite::params![
                session_id,
                mailbox_id,
                through_sequence,
                DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN,
                retry_exact_typed
            ],
            |row| {
                Ok(MailboxUnreadWakeup {
                    typed_test_request: row.get(6)?,
                    mailbox_id: mailbox_id.to_owned(),
                    message_id: row.get(0)?,
                    sequence: row.get(1)?,
                    unread_count: row.get(2)?,
                    sender_session_id: row.get(3)?,
                    sender_name: row.get(4)?,
                    topic: row.get(5)?,
                })
            },
        );
        match result {
            Ok(wakeup) => Ok(Some(wakeup)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(err) => Err(anyhow!(err).context("failed to query failed mailbox wake-up")),
        }
    }

    pub(crate) fn wakeups_for_session(
        &self,
        session_id: &str,
        recovery: MailboxWakeupRecovery,
    ) -> Result<Vec<MailboxUnreadWakeup>> {
        // Structured review results use mailbox durability as a result
        // transport, not as an edge-triggered prompt. Excluding that one
        // versioned topic keeps both ordinary and boot recovery from racing
        // the delegation wait that owns parent fan-in.
        let recovery_mode = match recovery {
            MailboxWakeupRecovery::NeverWoken => 0_i64,
            MailboxWakeupRecovery::AllUnreadAfterBoot => 1_i64,
        };
        let Some(connection) = self.connection_if_enabled() else {
            return Ok(Vec::new());
        };
        let mut statement = connection
            .prepare(
                "WITH unread AS (
                    SELECT msg.mailbox_id, msg.id, msg.sequence, msg.sender_session_id, msg.sender_name,
                           msg.topic, msg.notification_disposition, msg.test_request_json IS NOT NULL AS typed,
                           COUNT(*) OVER (PARTITION BY msg.mailbox_id) AS depth,
                           MAX(msg.created_at) OVER (PARTITION BY msg.mailbox_id) AS newest,
                           COUNT(msg.test_request_json) OVER (
                               PARTITION BY msg.mailbox_id ORDER BY msg.sequence
                           ) AS segment
                    FROM mailbox_participants mine JOIN mailbox_messages msg ON msg.mailbox_id=mine.mailbox_id
                    WHERE mine.session_id=?1 AND mine.left_at IS NULL AND msg.target_session_id=?1
                      AND msg.sequence>mine.processed_through AND COALESCE(msg.topic,'') NOT GLOB ?3
                 ), eligible AS (
                    SELECT *, ROW_NUMBER() OVER (
                        PARTITION BY mailbox_id, segment, typed ORDER BY sequence DESC
                    ) AS position
                    FROM unread WHERE ?2=1 OR notification_disposition='durableButNotWoken'
                 )
                 SELECT mailbox_id,id,sequence,depth,sender_session_id,sender_name,topic,typed
                 FROM eligible WHERE position=1
                 ORDER BY newest DESC,mailbox_id,sequence
                 LIMIT CASE WHEN ?2=1 THEN -1 ELSE 16 END",
            )
            .context("failed to prepare unread mailbox wake-up query")?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    session_id,
                    recovery_mode,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                |row| {
                    Ok(MailboxUnreadWakeup {
                        typed_test_request: row.get(7)?,
                        mailbox_id: row.get(0)?,
                        message_id: row.get(1)?,
                        sequence: row.get(2)?,
                        unread_count: row.get(3)?,
                        sender_session_id: row.get(4)?,
                        sender_name: row.get(5)?,
                        topic: row.get(6)?,
                    })
                },
            )
            .context("failed to query unread mailbox wake-ups")?;
        rows.map(|row| row.context("failed to decode unread mailbox wake-up"))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn unread_wakeups_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<MailboxUnreadWakeup>> {
        self.wakeups_for_session(session_id, MailboxWakeupRecovery::NeverWoken)
    }

    #[cfg(test)]
    pub(crate) fn read_range(
        &self,
        session_id: &str,
        mailbox_id: &str,
        after_sequence: Option<u64>,
        limit: u64,
    ) -> Result<MailboxReadResponse> {
        self.read_range_with_issuance(session_id, mailbox_id, after_sequence, limit, true)
    }

    pub(crate) fn read_range_with_issuance(
        &self,
        session_id: &str,
        mailbox_id: &str,
        after_sequence: Option<u64>,
        limit: u64,
        issue_receipt: bool,
    ) -> Result<MailboxReadResponse> {
        self.read_range_authorized(
            session_id,
            mailbox_id,
            after_sequence,
            limit,
            issue_receipt,
            || Ok(()),
        )
    }

    pub(crate) fn read_range_authorized<G>(
        &self,
        session_id: &str,
        mailbox_id: &str,
        after_sequence: Option<u64>,
        limit: u64,
        issue_receipt: bool,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxReadResponse> {
        let limit = limit.clamp(1, 200);
        let _write_guard = if issue_receipt {
            Some(self.lock_writer("recording mailbox page issuance")?)
        } else {
            None
        };
        let mut connection = self.connection()?;
        // Snapshot authorization, cursor, and rows together, including when
        // another store connection acknowledges concurrently.
        let transaction = if issue_receipt {
            begin_mailbox_write(&mut connection, "recording mailbox page issuance")?
        } else {
            connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
                .context("failed to begin mailbox preview snapshot")?
        };
        require_mailbox_read_participant(&transaction, mailbox_id, session_id)?;
        let processed_through = mailbox_processed_through(&transaction, mailbox_id, session_id)?;
        let after_sequence = after_sequence.unwrap_or(processed_through);
        let mut statement = transaction
            .prepare(
                "SELECT id, mailbox_id, sequence, sender_session_id, sender_name,
                        target_session_id, target_name, created_at, class, topic,
                        state_stamp, body, idempotency_key, unread_depth_at_append,
                        notification_disposition, test_request_json
                 FROM mailbox_messages
                 WHERE mailbox_id = ?1 AND sequence > ?2
                   AND NOT (
                     target_session_id = ?4
                     AND COALESCE(topic, '') GLOB ?5
                   )
                 ORDER BY sequence
                 LIMIT ?3",
            )
            .context("failed to prepare mailbox range query")?;
        let rows = statement
            .query_map(
                rusqlite::params![
                    mailbox_id,
                    after_sequence,
                    limit + 1,
                    session_id,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                mailbox_message_from_row,
            )
            .context("failed to query mailbox messages")?;
        let mut messages = rows
            .map(|row| row.context("failed to decode mailbox message"))
            .collect::<Result<Vec<_>>>()?;
        drop(statement);
        let has_more = messages.len() as u64 > limit;
        messages.truncate(limit as usize);
        let next_after_sequence = messages.last().map(|message| message.sequence);
        let receipt = if let Some(through) = next_after_sequence.filter(|_| issue_receipt) {
            let candidate = uuid::Uuid::new_v4().to_string();
            transaction.execute(
                "INSERT INTO mailbox_read_pages(receipt, mailbox_id, session_id, after_sequence, through_sequence)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(mailbox_id, session_id, after_sequence, through_sequence) DO NOTHING",
                rusqlite::params![candidate, mailbox_id, session_id, after_sequence, through],
            )?;
            Some(transaction.query_row(
                "SELECT receipt FROM mailbox_read_pages WHERE mailbox_id = ?1 AND session_id = ?2
                 AND after_sequence = ?3 AND through_sequence = ?4",
                rusqlite::params![mailbox_id, session_id, after_sequence, through],
                |row| row.get(0),
            )?)
        } else {
            None
        };
        let _authority = authorize()?;
        transaction
            .commit()
            .map_err(|err| mailbox_sqlite_write_error("committing mailbox page issuance", err))?;
        Ok(MailboxReadResponse {
            receipt_state: None,
            read_key: None,
            page_id: None,
            cursor_generation: None,
            reader_session_id: None,
            messages,
            after_sequence,
            processed_through,
            receipt,
            has_more,
            next_after_sequence,
        })
    }

    pub(crate) fn read_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<MailboxMessage> {
        let connection = self.connection()?;
        // One read transaction: the message, the caller's membership and the
        // recipient's cursor come from the same snapshot.
        let read = connection
            .unchecked_transaction()
            .context("failed to begin the mailbox message read")?;
        let mut message = read
            .query_row(
                "SELECT id, mailbox_id, sequence, sender_session_id, sender_name,
                        target_session_id, target_name, created_at, class, topic,
                        state_stamp, body, idempotency_key, unread_depth_at_append,
                        notification_disposition, test_request_json
                 FROM mailbox_messages
                 WHERE id = ?1
                   AND NOT (
                     target_session_id = ?2
                     AND COALESCE(topic, '') GLOB ?3
                   )",
                rusqlite::params![
                    message_id,
                    session_id,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                mailbox_message_from_row,
            )
            .map_err(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => mailbox_store_error(
                    MailboxStoreErrorKind::NotFound,
                    "mailbox message not found",
                ),
                other => anyhow!(other),
            })?;
        require_mailbox_read_participant(&read, &message.mailbox_id, session_id)?;
        attach_mailbox_message_current_status(&read, &mut message)?;
        Ok(message)
    }

    pub(crate) fn acknowledge(
        &self,
        session_id: &str,
        mailbox_id: &str,
        expected_processed_through: u64,
        processed_through: u64,
    ) -> Result<MailboxSummary> {
        self.acknowledge_validated(
            session_id,
            mailbox_id,
            None,
            expected_processed_through,
            processed_through,
            None,
        )
        .map(|r| r.0)
    }

    #[cfg(test)]
    pub(crate) fn acknowledge_page(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: &str,
    ) -> Result<MailboxSummary> {
        self.acknowledge_validated(session_id, mailbox_id, Some(receipt), 0, 0, None)
            .map(|r| r.0)
    }

    fn acknowledge_page_with_declaration(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: &str,
        generation: Option<u64>,
    ) -> Result<(MailboxSummary, u64)> {
        self.acknowledge_validated(session_id, mailbox_id, Some(receipt), 0, 0, generation)
    }

    fn acknowledge_validated(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: Option<&str>,
        expected_processed_through: u64,
        processed_through: u64,
        declaration_generation: Option<u64>,
    ) -> Result<(MailboxSummary, u64)> {
        self.acknowledge_authorized_with_declaration(
            session_id,
            mailbox_id,
            receipt,
            expected_processed_through,
            processed_through,
            declaration_generation,
            || Ok(()),
        )
    }

    pub(crate) fn acknowledge_authorized<G>(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: Option<&str>,
        expected_processed_through: u64,
        processed_through: u64,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<MailboxSummary> {
        self.acknowledge_authorized_with_declaration(
            session_id,
            mailbox_id,
            receipt,
            expected_processed_through,
            processed_through,
            None,
            authorize,
        )
        .map(|result| result.0)
    }

    fn acknowledge_authorized_with_declaration<G>(
        &self,
        session_id: &str,
        mailbox_id: &str,
        receipt: Option<&str>,
        mut expected_processed_through: u64,
        mut processed_through: u64,
        declaration_generation: Option<u64>,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<(MailboxSummary, u64)> {
        if processed_through < expected_processed_through {
            return Err(mailbox_store_error(
                MailboxStoreErrorKind::Validation,
                "mailbox acknowledgement cannot move backwards",
            ));
        }
        let write_guard = self.lock_writer("waiting to begin mailbox acknowledgement")?;
        let mut connection = self.connection()?;
        let transaction =
            begin_mailbox_write(&mut connection, "beginning mailbox acknowledgement")?;
        require_mailbox_participant(&transaction, mailbox_id, session_id)?;
        let current = mailbox_processed_through(&transaction, mailbox_id, session_id)?;
        let mut receipt_through = None;
        if let Some(receipt) = receipt {
            let page = transaction.query_row(
                "SELECT after_sequence, through_sequence FROM mailbox_read_pages
                 WHERE receipt = ?1 AND mailbox_id = ?2 AND session_id = ?3",
                rusqlite::params![receipt, mailbox_id, session_id],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            ).optional()?.ok_or_else(|| mailbox_store_error(
                MailboxStoreErrorKind::Validation, "mailbox receipt was not issued to this participant and mailbox; read again",
            ))?;
            // A later page must not acknowledge an earlier unprocessed visible
            // page, even if both have been read. Hidden review rows are not gaps.
            if page.1 > current
                && transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox_messages WHERE mailbox_id = ?1
                 AND sequence > ?2 AND sequence <= ?3
                 AND NOT (target_session_id = ?4 AND COALESCE(topic, '') GLOB ?5))",
                    rusqlite::params![
                        mailbox_id,
                        current,
                        page.0,
                        session_id,
                        DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                    ],
                    |row| row.get::<_, bool>(0),
                )?
            {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "mailbox receipt skips an unacknowledged page; read from the current cursor and process it first",
                ));
            }
            expected_processed_through = current;
            processed_through = page.1.max(current);
            receipt_through = Some(page.1);
        }
        let latest_sequence: u64 = transaction.query_row(
            "SELECT next_sequence - 1 FROM mailboxes WHERE id = ?1",
            rusqlite::params![mailbox_id],
            |row| row.get(0),
        )?;
        if processed_through > latest_sequence {
            return Err(mailbox_store_error(
                MailboxStoreErrorKind::Validation,
                format!(
                    "mailbox acknowledgement {} exceeds latest sequence {}",
                    processed_through, latest_sequence
                ),
            ));
        }
        if processed_through > current {
            if expected_processed_through != current {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "mailbox acknowledgement conflict: cursor changed; read again",
                ));
            }
            // Numeric compatibility is NOT a bypass. Every visible row in the
            // advance must have been issued; already processed history needs no
            // backfill at upgrade. Own messages remain visible, hidden review
            // payloads do not. Issuance records never certify comprehension.
            let unissued = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM mailbox_messages m WHERE m.mailbox_id = ?1
                 AND m.sequence > ?2 AND m.sequence <= ?3
                 AND NOT (m.target_session_id = ?4 AND COALESCE(m.topic, '') GLOB ?5)
                 AND NOT EXISTS(SELECT 1 FROM mailbox_read_pages p
                     WHERE p.mailbox_id = m.mailbox_id AND p.session_id = ?4
                     AND p.after_sequence < m.sequence
                     AND p.through_sequence >= m.sequence))",
                rusqlite::params![
                    mailbox_id,
                    current,
                    processed_through,
                    session_id,
                    DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN
                ],
                |row| row.get::<_, bool>(0),
            )?;
            if unissued {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    "mailbox acknowledgement includes messages not issued to this participant; read from the current cursor using the current MCP/CLI bridge, process, then acknowledge. Old bridges without issueReceipt only preview: upgrade/restart the bridge or use the current CLI",
                ));
            }
        }
        let updated = transaction
            .execute(
                "UPDATE mailbox_participants
                 SET processed_through = ?4
                 WHERE mailbox_id = ?1
                   AND session_id = ?2
                   AND left_at IS NULL
                   AND processed_through = ?3",
                rusqlite::params![
                    mailbox_id,
                    session_id,
                    expected_processed_through,
                    processed_through
                ],
            )
            .context("failed to update mailbox acknowledgement")?;
        if updated == 0 {
            let current_processed_through = transaction
                .query_row(
                    "SELECT processed_through
                     FROM mailbox_participants
                     WHERE mailbox_id = ?1
                       AND session_id = ?2
                       AND left_at IS NULL",
                    rusqlite::params![mailbox_id, session_id],
                    |row| row.get::<_, u64>(0),
                )
                .map_err(|err| match err {
                    rusqlite::Error::QueryReturnedNoRows => mailbox_store_error(
                        MailboxStoreErrorKind::NotFound,
                        "mailbox participant not found",
                    ),
                    other => anyhow!(other),
                })?;
            if current_processed_through < processed_through {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::Conflict,
                    format!(
                        "mailbox acknowledgement conflict: processedThrough no longer equals {}",
                        expected_processed_through
                    ),
                ));
            }
        }
        let summary =
            mailbox_summaries_in_scope(&transaction, session_id, false, Some(mailbox_id))?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    mailbox_store_error(
                        MailboxStoreErrorKind::NotFound,
                        "mailbox not found while acknowledging",
                    )
                })?;
        if let (Some(receipt), Some(through), Some(generation)) =
            (receipt, receipt_through, declaration_generation)
        {
            transaction.execute(
                "INSERT INTO mailbox_continuation_declarations(session_id, mailbox_id, receipt, through_sequence, turn_generation, declared_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(session_id, mailbox_id, receipt) DO UPDATE SET
                   turn_generation=excluded.turn_generation, declared_at=excluded.declared_at",
                rusqlite::params![session_id, mailbox_id, receipt, through, generation, stamp_now()],
            )?;
        }
        let _authority = authorize()?;
        transaction
            .commit()
            .map_err(|err| mailbox_sqlite_write_error("committing mailbox acknowledgement", err))?;
        drop(connection);
        drop(write_guard);
        Ok((summary, receipt_through.unwrap_or(processed_through)))
    }
}

pub(crate) fn begin_mailbox_write<'connection>(
    connection: &'connection mut rusqlite::Connection,
    operation: &str,
) -> Result<rusqlite::Transaction<'connection>> {
    connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| mailbox_sqlite_write_error(operation, err))
}

pub(crate) fn mailbox_sqlite_write_error(operation: &str, err: rusqlite::Error) -> anyhow::Error {
    if matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    ) {
        return mailbox_store_error(
            MailboxStoreErrorKind::Retryable,
            format!(
                "mailbox storage is temporarily busy while {operation}; no mailbox write was \
                 committed by this operation, so retry the same request"
            ),
        );
    }
    anyhow!(err).context(format!("failed while {operation}"))
}

pub(crate) fn validate_mailbox_append_input(input: &MailboxAppendInput) -> Result<()> {
    validate_mailbox_append_shape(input)?;
    if reserved_delegation_review_message(input.topic.as_deref(), &input.idempotency_key) {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "delegation review topics and keys are reserved for internal result custody",
        ));
    }
    Ok(())
}

fn validate_mailbox_append_shape(input: &MailboxAppendInput) -> Result<()> {
    if input.sender_session_id == input.target_session_id {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox messages must target another session",
        ));
    }
    if input.sender_session_id.trim().is_empty()
        || input.target_session_id.trim().is_empty()
        || input.idempotency_key.trim().is_empty()
    {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox sender, target, and idempotency key are required",
        ));
    }
    if input.body.trim().is_empty() {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox message cannot be empty",
        ));
    }
    if input.idempotency_key.len() > 256 {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            "mailbox idempotency key exceeds 256 bytes",
        ));
    }
    if input.body.len() > MAX_MAILBOX_BODY_BYTES {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            format!("mailbox body exceeds {MAX_MAILBOX_BODY_BYTES} bytes"),
        ));
    }
    if input
        .topic
        .as_ref()
        .is_some_and(|topic| topic.len() > MAX_MAILBOX_METADATA_BYTES)
    {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            format!("mailbox topic exceeds {MAX_MAILBOX_METADATA_BYTES} bytes"),
        ));
    }
    if input
        .state_stamp
        .as_ref()
        .is_some_and(|state_stamp| state_stamp.len() > MAX_MAILBOX_METADATA_BYTES)
    {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::Validation,
            format!("mailbox state stamp exceeds {MAX_MAILBOX_METADATA_BYTES} bytes"),
        ));
    }
    Ok(())
}

pub(crate) fn mailbox_participant_key(left: &str, right: &str) -> String {
    let mut participants = [left, right];
    participants.sort_unstable();
    serde_json::to_string(&participants).expect("mailbox participant ids should serialize")
}

pub(crate) fn upsert_mailbox_participant(
    transaction: &rusqlite::Transaction<'_>,
    mailbox_id: &str,
    session_id: &str,
    display_name: &str,
    now: &str,
    preserve_name: bool,
) -> Result<()> {
    transaction
        .execute(
            "INSERT INTO mailbox_participants(
               mailbox_id, session_id, display_name, processed_through, joined_at, left_at
             ) VALUES(?1, ?2, ?3, 0, ?4, NULL)
             ON CONFLICT(mailbox_id, session_id) DO UPDATE SET
               display_name = CASE WHEN ?5 THEN display_name ELSE excluded.display_name END",
            rusqlite::params![mailbox_id, session_id, display_name, now, preserve_name],
        )
        .context("failed to upsert mailbox participant")?;
    Ok(())
}

pub(crate) fn mailbox_message_for_idempotency_key(
    connection: &rusqlite::Connection,
    sender_session_id: &str,
    idempotency_key: &str,
) -> Result<Option<MailboxIdempotencyRecord>> {
    match connection.query_row(
        "SELECT mailbox_id, id, sequence, sender_name, target_session_id,
                target_name, body, topic, state_stamp, unread_depth_at_append,
                dispatch_outcome, test_request_json, test_request_scope_json
         FROM mailbox_messages
         WHERE sender_session_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![sender_session_id, idempotency_key],
        |row| {
            Ok(MailboxIdempotencyRecord {
                test_request: mailbox_test_payload_from_row(row, 11)?,
                test_request_scope: mailbox_test_scope_from_row(row, 12)?,
                sender_session_id: sender_session_id.to_owned(),
                idempotency_key: idempotency_key.to_owned(),
                mailbox_id: row.get(0)?,
                message_id: row.get(1)?,
                sequence: row.get(2)?,
                sender_name: row.get(3)?,
                target_session_id: row.get(4)?,
                target_name: row.get(5)?,
                body: row.get(6)?,
                topic: row.get(7)?,
                state_stamp: row.get(8)?,
                unread_depth_at_append: row.get(9)?,
                dispatch_outcome: row.get(10)?,
            })
        },
    ) {
        Ok(message) => Ok(Some(message)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(err) => Err(err).context("failed to look up mailbox idempotency key"),
    }
}

pub(crate) fn mailbox_message_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<MailboxMessage> {
    let notification_state: String = row.get(14)?;
    Ok(MailboxMessage {
        test_request: mailbox_test_payload_from_row(row, 15)?,
        notification_cause: None,
        id: row.get(0)?,
        mailbox_id: row.get(1)?,
        sequence: row.get(2)?,
        sender_session_id: row.get(3)?,
        sender_name: row.get(4)?,
        target_session_id: row.get(5)?,
        target_name: row.get(6)?,
        created_at: row.get(7)?,
        class: row.get(8)?,
        topic: row.get(9)?,
        state_stamp: row.get(10)?,
        body: row.get(11)?,
        idempotency_key: row.get(12)?,
        unread_depth_at_append: row.get(13)?,
        notification_summary: mailbox_wake_state_sentence(&notification_state),
        notification_state,
        current_status: None,
    })
}

pub(crate) fn mailbox_summaries_for_session(
    connection: &rusqlite::Connection,
    session_id: &str,
) -> Result<Vec<MailboxSummary>> {
    mailbox_summaries_for_session_with_empty(connection, session_id, false)
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_MAILBOX_SUMMARY_ROW: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(crate) fn mailbox_summaries_for_session_with_empty(
    connection: &rusqlite::Connection,
    session_id: &str,
    include_empty: bool,
) -> Result<Vec<MailboxSummary>> {
    mailbox_summaries_in_scope(connection, session_id, include_empty, None)
}

fn mailbox_summaries_in_scope(
    connection: &rusqlite::Connection,
    session_id: &str,
    include_empty: bool,
    mailbox_id: Option<&str>,
) -> Result<Vec<MailboxSummary>> {
    // An acknowledgement holds the writer and connection. Use the mailbox key
    // in SQL so unread counts, latest messages and participants stay target-only.
    let mailbox_filter = if mailbox_id.is_some() {
        "AND m.id = ?4"
    } else {
        ""
    };
    let mut statement = connection
        .prepare(&format!(
            "SELECT m.id, COALESCE(latest.sequence, 0),
                    (
                      SELECT COUNT(*)
                      FROM mailbox_messages unread
                      WHERE unread.mailbox_id = m.id
                        AND unread.target_session_id = ?1
                        AND unread.sequence > mine.processed_through
                        AND COALESCE(unread.topic, '') NOT GLOB ?2
                    ),
                    latest.body, latest.created_at
             FROM mailboxes m
             JOIN mailbox_participants mine
               ON mine.mailbox_id = m.id AND mine.session_id = ?1
             LEFT JOIN mailbox_messages latest
               ON latest.mailbox_id = m.id
              AND latest.sequence = (
                SELECT MAX(candidate.sequence)
                FROM mailbox_messages candidate
                WHERE candidate.mailbox_id = m.id
                  AND COALESCE(candidate.topic, '') NOT GLOB ?2
              )
             WHERE mine.left_at IS NULL AND (?3 OR latest.id IS NOT NULL) {mailbox_filter}
             ORDER BY COALESCE(latest.created_at, m.created_at) DESC, m.id",
        ))
        .context("failed to prepare mailbox summary query")?;
    let params: [&dyn rusqlite::ToSql; 3] = [
        &session_id,
        &DELEGATION_REVIEW_CONTROL_TOPIC_PATTERN,
        &include_empty,
    ];
    let params = params
        .into_iter()
        .chain(mailbox_id.iter().map(|id| id as &dyn rusqlite::ToSql));
    let rows = statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .context("failed to query mailbox summaries")?;
    let mut summaries = Vec::new();
    for row in rows {
        let (id, latest_sequence, unread_count, latest_body, latest_message_at) =
            row.context("failed to decode mailbox summary")?;
        #[cfg(test)]
        TEST_MAILBOX_SUMMARY_ROW.with(|slot| {
            if let Some(observe) = slot.borrow_mut().as_mut() {
                observe(&id);
            }
        });
        summaries.push(MailboxSummary {
            participants: mailbox_participants(connection, &id)?,
            id,
            latest_sequence,
            unread_count,
            latest_message_preview: latest_body.map(|body| mailbox_preview(&body)),
            latest_message_at,
        });
    }
    Ok(summaries)
}

pub(crate) fn mailbox_participants(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
) -> Result<Vec<MailboxParticipant>> {
    let mut statement = connection
        .prepare(
            "SELECT session_id, display_name, processed_through, left_at
             FROM mailbox_participants
             WHERE mailbox_id = ?1
             ORDER BY session_id",
        )
        .context("failed to prepare mailbox participant query")?;
    let rows = statement
        .query_map(rusqlite::params![mailbox_id], |row| {
            Ok(MailboxParticipant {
                session_id: row.get(0)?,
                display_name: row.get(1)?,
                processed_through: row.get(2)?,
                left_at: row.get(3)?,
            })
        })
        .context("failed to query mailbox participants")?;
    rows.map(|row| row.context("failed to decode mailbox participant"))
        .collect()
}

pub(crate) fn mailbox_participant_retired_during_read(before_page: bool) -> ApiError {
    ApiError::conflict(
        "participant_retired_during_read; this mailbox participant is marked as departed; verify current session membership before repeating the identical read",
    )
    .with_kind(ApiErrorKind::MailboxParticipantRetiredDuringRead { before_page })
}

pub(crate) fn require_mailbox_read_participant(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
    session_id: &str,
) -> Result<()> {
    if let Err(error) = require_mailbox_participant(connection, mailbox_id, session_id) {
        // Only an existing row for this exact reader distinguishes retirement
        // from an unknown mailbox. The caller owns the same read transaction.
        if error
            .downcast_ref::<MailboxStoreError>()
            .is_some_and(|error| error.kind == MailboxStoreErrorKind::NotFound)
        {
            let retired: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox_participants
                 WHERE mailbox_id=?1 AND session_id=?2 AND left_at IS NOT NULL)",
                    rusqlite::params![mailbox_id, session_id],
                    |row| row.get(0),
                )
                .context("failed to inspect retired mailbox reader")?;
            if retired {
                return Err(mailbox_store_error(
                    MailboxStoreErrorKind::ParticipantRetiredDuringRead,
                    "mailbox participant is marked as departed during this read",
                ));
            }
        }
        return Err(error);
    }
    Ok(())
}

fn require_mailbox_participant(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
    session_id: &str,
) -> Result<()> {
    let exists = connection
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM mailbox_participants
               WHERE mailbox_id = ?1 AND session_id = ?2 AND left_at IS NULL
             )",
            rusqlite::params![mailbox_id, session_id],
            |row| row.get::<_, bool>(0),
        )
        .context("failed to authorize mailbox participant")?;
    if !exists {
        return Err(mailbox_store_error(
            MailboxStoreErrorKind::NotFound,
            "mailbox not found for this session",
        ));
    }
    Ok(())
}

pub(crate) fn mailbox_processed_through(
    connection: &rusqlite::Connection,
    mailbox_id: &str,
    session_id: &str,
) -> Result<u64> {
    connection
        .query_row(
            "SELECT processed_through FROM mailbox_participants
             WHERE mailbox_id = ?1 AND session_id = ?2",
            rusqlite::params![mailbox_id, session_id],
            |row| row.get(0),
        )
        .context("failed to read mailbox participant cursor")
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
#[path = "mailboxes_store_tests.rs"]
mod mailbox_store_tests;
