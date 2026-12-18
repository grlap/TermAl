// Immutable terminal custody under the existing delegated-review mailbox owner.
// Submission envelopes remain untouched. No primary history vector or new store.

use crate::delegations::review_custody::{
    REVIEW_CUSTODY_SLOT_KIND, ReviewCustodySlot, ReviewPublicationProof, decode_review_slots,
    decode_review_slots_with_chain, decode_review_value, encode_review_value, review_candidate_id,
    review_capacity_error, review_publication_head, review_slot_rows_on,
};
use crate::delegations::review_results::{
    DELEGATION_REVIEW_RESULT_SCHEMA_VERSION, delegation_result_from_review_envelope,
    delegation_review_result_idempotency_key, validated_review_submission_envelope,
};
use crate::delegations::{
    FOLLOWUP_CANCELED_BEFORE_START_SUMMARY, delegation_child_authoritative_output_for_delegation,
    delegation_child_authoritative_output_for_delegation_before_prompt, delegation_is_terminal,
    delegation_result_for_policy, delegation_result_for_record_in_state,
    delegation_result_for_record_in_state_before_prompt, delegation_result_output_is_summary_only,
    delegation_result_output_page, delegation_uses_transcript_completeness_provenance,
    find_parent_delegation_index_locked, validate_delegation_result_output_page,
};
use crate::federation::security::{federation_mac, federation_random};
use crate::mailboxes::{
    MAX_MAILBOX_BODY_BYTES, MailboxAppendInput, MailboxIdempotencyRecord, MailboxStore,
    begin_mailbox_write, mailbox_api_error, max_occupied_delegation_review_submission_attempt_on,
};
use crate::state::{AppState, StateInner};
use crate::wire::{
    ApiError, DelegationMode, DelegationRecord, DelegationResult, DelegationResultOutputResponse,
    DelegationResultResponse, DelegationResultSelection, DelegationReviewMailboxResult,
    DelegationStatus, DelegationWritePolicy, RetainedReviewAttemptIdentity,
};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
pub(crate) const REVIEW_ATTEMPT_TOPIC: &str = "delegation-review-terminal/v1";
pub(crate) const REVIEW_ATTEMPT_KEY_PREFIX: &str = "delegation-review-terminal-v1";
pub(crate) const REVIEW_ATTEMPT_AUTH_KEY: &str = "delegation_review_terminal_auth_v1";
pub(crate) const MAX_RETAINED_REVIEW_ATTEMPTS: u32 = 64;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_REVIEW_ATTEMPT_AFTER_APPEND: std::cell::RefCell<Option<Box<dyn FnOnce() -> bool>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_REVIEW_BEFORE_FOLLOWUP_RESERVATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_REVIEW_CUSTODY_AFTER_CONFIRM_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce() -> bool>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_REVIEW_CUSTODY_AFTER_NEUTRALIZE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce() -> bool>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_REVIEW_CUSTODY_AFTER_CUT_VALIDATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_REVIEW_FOLLOWUP_AFTER_RECUT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static TEST_REVIEW_FOLLOWUP_AFTER_RECUT_ADOPTION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    // Between the parent packet's unguarded discovery check and the owner guard.
    pub(crate) static TEST_REVIEW_PACKET_BEFORE_OWNER_GUARD: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReviewAttemptProvenance {
    pub(crate) submission: String,
    submission_message_id: Option<String>,
    pub(crate) raw_output_available: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewAttemptReadState {
    pub(crate) original_project_id: Option<String>,
    pub(crate) current_submission_attempt: Option<u32>,
    /// Publication is historical truth, never certification of a later input.
    pub(crate) disposition: String,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReviewAttemptSnapshot {
    #[serde(default)]
    pub(crate) project_basis_recorded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) original_project_id: Option<String>,
    pub(crate) schema_version: u32,
    pub(crate) kind: String,
    pub(crate) parent_session_id: String,
    pub(crate) delegation_id: String,
    pub(crate) child_session_id: String,
    pub(crate) submission_attempt: u32,
    pub(crate) write_policy: DelegationWritePolicy,
    pub(crate) result: DelegationResult,
    pub(crate) provenance: ReviewAttemptProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) confirmed_no_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) structured_result_promoted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) original_output_unavailable: Option<bool>,
    original_submission_body: Option<String>,
    pub(crate) raw_output: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SignedReviewAttempt {
    pub(crate) payload: String,
    pub(crate) authentication_tag: String,
}

pub(crate) fn review_attempt_key(id: &str, attempt: u32) -> String {
    format!("{REVIEW_ATTEMPT_KEY_PREFIX}-{id}-{attempt}")
}

pub(crate) fn review_attempt_corrupt() -> ApiError {
    ApiError::conflict("retained review attempt is corrupt or has unproven host provenance")
}

pub(crate) fn review_attempt_mac(key: &str, payload: &str) -> Result<Vec<u8>, ApiError> {
    // A fixed, NUL-terminated domain followed by one exact JSON payload.
    federation_mac(
        key.as_bytes(),
        &[REVIEW_ATTEMPT_TOPIC.as_bytes(), b"\0", payload.as_bytes()],
    )
    .map_err(|_| review_attempt_corrupt())
}

impl MailboxStore {
    // Opaque coordination metadata, preserved by existing migrations/readers.
    // Never returned through mailbox reads or created by a historical read.
    pub(crate) fn review_attempt_auth_key(
        &self,
        create: bool,
    ) -> Result<Option<zeroize::Zeroizing<String>>> {
        let _writer = if create {
            Some(self.lock_writer("retaining review result authentication")?)
        } else {
            None
        };
        let mut connection = self.connection()?;
        let read_key = |connection: &rusqlite::Connection| -> rusqlite::Result<Option<String>> {
            connection
                .query_row(
                    "SELECT value FROM meta WHERE key=?1",
                    rusqlite::params![REVIEW_ATTEMPT_AUTH_KEY],
                    |row| row.get(0),
                )
                .optional()
        };
        let key = if create {
            let transaction =
                begin_mailbox_write(&mut connection, "initializing review result authentication")?;
            if read_key(&transaction)?.is_none() {
                let history: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM mailbox_messages WHERE topic=?1)",
                    rusqlite::params![REVIEW_ATTEMPT_TOPIC],
                    |row| row.get(0),
                )?;
                if history {
                    bail!(
                        "review authentication key is missing over retained history; refusing regeneration"
                    )
                }
                let random =
                    zeroize::Zeroizing::new(federation_random::<32>().map_err(|_| {
                        anyhow!("OS randomness unavailable for review result custody")
                    })?);
                let generated = zeroize::Zeroizing::new(
                    random
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>(),
                );
                transaction.execute(
                    "INSERT OR IGNORE INTO meta(key,value) VALUES(?1,?2)",
                    rusqlite::params![REVIEW_ATTEMPT_AUTH_KEY, generated.as_str()],
                )?;
            }
            let winning = read_key(&transaction)?;
            transaction
                .commit()
                .context("failed to commit review authentication key")?;
            winning
        } else {
            read_key(&connection)?
        };
        if key
            .as_ref()
            .is_some_and(|k| k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            bail!("review result authentication metadata is corrupt");
        }
        Ok(key.map(zeroize::Zeroizing::new))
    }
}

pub(crate) fn validate_review_snapshot(
    snapshot: &ReviewAttemptSnapshot,
    parent: &str,
    delegation: &str,
    child: &str,
    attempt: u32,
    policy: &DelegationWritePolicy,
) -> Result<(), ApiError> {
    if snapshot.schema_version != 1
        || snapshot.kind != REVIEW_ATTEMPT_TOPIC
        || snapshot.parent_session_id != parent
        || snapshot.delegation_id != delegation
        || snapshot.child_session_id != child
        || snapshot.submission_attempt != attempt
        || snapshot.write_policy != *policy
        || snapshot.result.delegation_id != delegation
        || snapshot.result.child_session_id != child
        || !delegation_is_terminal(snapshot.result.status)
        || snapshot.provenance.raw_output_available != snapshot.raw_output.is_some()
        || !matches!(
            snapshot.provenance.submission.as_str(),
            "validated" | "missing" | "corrupt"
        )
    {
        return Err(review_attempt_corrupt());
    }
    Ok(())
}

fn review_legacy_identity_error() -> ApiError {
    ApiError::conflict(
        "legacy review attempt identity is unavailable; the current evidence remains accessible, but continuation requires a new delegation",
    )
}

// Legacy project recovery uses only consistent native host facts. The new
// commissioning field and authenticated snapshot remain authoritative even if
// the parent later moves, disappears, pauses, or loses its runtime.
pub(crate) fn review_original_project_locked<'a>(
    inner: &'a StateInner,
    record: &'a DelegationRecord,
) -> Option<&'a str> {
    if record.project_basis_recorded || record.original_project_id.is_some() {
        return record
            .original_project_id
            .as_deref()
            .filter(|project| !project.trim().is_empty());
    }
    let parent = &inner.sessions[inner.find_session_index(&record.parent_session_id)?];
    let child = &inner.sessions[inner.find_session_index(&record.child_session_id)?];
    if !parent.is_local_session()
        || !child.is_local_session()
        || parent.session.parent_delegation_id.is_some()
        || child.session.parent_delegation_id.as_deref() != Some(record.id.as_str())
    {
        return None;
    }
    let project = parent.session.project_id.as_deref()?;
    (!project.trim().is_empty() && child.session.project_id.as_deref() == Some(project))
        .then_some(project)
}

/// A failed publication of a terminal review attempt, as the parent packet
/// last saw it, with the delegation record identity it was seen at.
#[derive(Clone, Debug)]
pub(crate) struct ReviewPacketRetentionFailure {
    pub(crate) record: String,
    pub(crate) error: String,
}

/// The parts of a delegation record whose change makes a remembered packet
/// retention failure worth retrying: its status, completion and attempt.
fn review_packet_record_identity(record: &DelegationRecord) -> String {
    format!(
        "{:?}|{}|{}",
        record.status,
        record.completed_at.as_deref().unwrap_or(""),
        record.review_result_submission_attempt
    )
}

/// The parent packet publishes only a completed or failed attempt that is
/// still the delegation's current one.
fn terminal_review_attempt(record: &DelegationRecord, attempt: u32) -> bool {
    record.review_result_submission_attempt == attempt
        && matches!(
            record.status,
            DelegationStatus::Completed | DelegationStatus::Failed
        )
}

fn review_requester_project_locked(
    inner: &StateInner,
    requester: &str,
) -> Result<String, ApiError> {
    let index = inner
        .find_session_index(requester)
        .ok_or_else(|| ApiError::not_found("review result is unavailable"))?;
    let root = &inner.sessions[index];
    if root.hidden
        || !root.is_local_session()
        || root.engram.observation_delete_requested
        || root.session.parent_delegation_id.is_some()
        || inner
            .find_delegation_index_by_child_session_id(requester)
            .is_some()
    {
        return Err(ApiError::not_found("review result is unavailable"));
    }
    root.session
        .project_id
        .as_ref()
        .filter(|project| !project.trim().is_empty())
        .cloned()
        .ok_or_else(|| ApiError::not_found("review result is unavailable"))
}

pub(crate) fn review_snapshot_matches_inner(
    inner: &StateInner,
    snapshot: &ReviewAttemptSnapshot,
) -> bool {
    review_snapshot_matches_before_prompt(inner, snapshot, None)
}

pub(crate) fn review_snapshot_matches_before_prompt(
    inner: &StateInner,
    snapshot: &ReviewAttemptSnapshot,
    admitted_prompt: Option<&str>,
) -> bool {
    let Some(index) = inner.find_delegation_index(&snapshot.delegation_id) else {
        return false;
    };
    let current = &inner.delegations[index];
    let current_raw = if delegation_result_output_is_summary_only(current) {
        None
    } else {
        inner
            .find_session_index(&current.child_session_id)
            .and_then(|i| {
                delegation_child_authoritative_output_for_delegation_before_prompt(
                    &inner.sessions[i].session,
                    current,
                    admitted_prompt,
                )
            })
    };
    let current_confirmed_no_output = (delegation_uses_transcript_completeness_provenance(current)
        && current.attempt.failed_without_output)
        .then_some(true);
    let current_structured_result_promoted = (current.status == DelegationStatus::Failed)
        .then_some(
            current.review_result_schema_version == Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION),
        );
    let current_original_output_unavailable =
        current.attempt.original_output_unavailable.then_some(true);
    let (normalized_snapshot_result, _) = normalize_retained_review_attempt_delivery(snapshot);
    current.parent_session_id == snapshot.parent_session_id
        && review_original_project_locked(inner, current) == snapshot.original_project_id.as_deref()
        && current.child_session_id == snapshot.child_session_id
        && current.review_result_submission_attempt == snapshot.submission_attempt
        && current.write_policy == snapshot.write_policy
        && delegation_result_for_record_in_state_before_prompt(inner, current, admitted_prompt)
            .as_deref()
            == Some(&normalized_snapshot_result)
        && current.status == snapshot.result.status
        && delegation_is_terminal(current.status)
        && current_confirmed_no_output == snapshot.confirmed_no_output
        && current_structured_result_promoted == snapshot.structured_result_promoted
        && current_original_output_unavailable == snapshot.original_output_unavailable
        && current_raw == snapshot.raw_output.as_deref()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReservedReviewCapture {
    pub(crate) next_submission_attempt: u32,
    pub(crate) capture_key: String,
}

impl AppState {
    fn review_attempt_read_state(
        &self,
        snapshot: &ReviewAttemptSnapshot,
        selected_id: &str,
    ) -> ReviewAttemptReadState {
        let (current_attempt, original_project_id) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let current = inner
                .find_delegation_index(&snapshot.delegation_id)
                .map(|i| &inner.delegations[i]);
            (
                current.map(|record| record.review_result_submission_attempt),
                snapshot.original_project_id.clone().or_else(|| {
                    (!snapshot.project_basis_recorded)
                        .then_some(current)
                        .flatten()
                        .and_then(|record| review_original_project_locked(&inner, record))
                        .map(str::to_owned)
                }),
            )
        };
        // This is a live observation, separate from immutable result bytes.
        // Validate through the existing archive owner. A later damaged row
        // must neither revoke the selected id nor certify it as the head.
        let head = (|| -> Result<(Option<String>, bool, bool), ApiError> {
            let rows = self.review_custody_rows_read_only(
                Some(&snapshot.child_session_id),
                &snapshot.delegation_id,
            )?;
            let key = self
                .mailbox_store
                .review_attempt_auth_key(false)
                .map_err(mailbox_api_error)?
                .ok_or_else(review_attempt_corrupt)?;
            let mut verified = Vec::new();
            let mut uncertain = false;
            for row in &rows {
                match decode_review_slots_with_chain(
                    std::slice::from_ref(row),
                    &snapshot.parent_session_id,
                    &snapshot.delegation_id,
                    &snapshot.child_session_id,
                    &snapshot.write_policy,
                    &key,
                    false,
                ) {
                    Ok(slots) => verified.extend(slots),
                    Err(_) => uncertain = true,
                }
            }
            let later_attempt = verified.iter().any(|slot| {
                slot.submission_attempt > snapshot.submission_attempt && slot.publication.is_some()
            });
            if !verified.iter().any(|slot| {
                slot.submission_attempt == snapshot.submission_attempt
                    && slot
                        .publication
                        .as_ref()
                        .is_some_and(|proof| proof.result_id == selected_id)
            }) {
                return Ok((None, true, later_attempt));
            }
            let latest = verified
                .iter()
                .filter(|slot| slot.submission_attempt == snapshot.submission_attempt)
                .filter_map(|slot| slot.publication.as_ref())
                .max_by_key(|proof| proof.ordinal)
                .map(|proof| proof.result_id.clone());
            Ok((latest, uncertain, later_attempt))
        })();
        let superseded_publication = head.as_ref().is_ok_and(|(latest, _, _)| {
            latest
                .as_deref()
                .is_some_and(|latest| latest != selected_id)
        });
        ReviewAttemptReadState {
            original_project_id,
            current_submission_attempt: current_attempt,
            disposition: if superseded_publication
                || head
                    .as_ref()
                    .is_ok_and(|(_, _, later_attempt)| *later_attempt)
                || current_attempt.is_some_and(|attempt| attempt > snapshot.submission_attempt)
            {
                "superseded"
            } else if !head.as_ref().is_ok_and(|(latest, uncertain, _)| {
                !uncertain && latest.as_deref() == Some(selected_id)
            }) {
                "published_head_unavailable"
            } else if current_attempt == Some(snapshot.submission_attempt) {
                "published"
            } else {
                "published_current_unavailable"
            }
            .to_owned(),
        }
    }
    pub(crate) fn review_attempt_storage_enabled(&self) -> bool {
        #[cfg(test)]
        if self.mailbox_store.connection_if_enabled().is_none() {
            return false;
        }
        true
    }

    /// Exact-id archive projection. The requester stays itself; no parent API,
    /// recovery, publication, receipt finalization, or lifecycle refresh runs.
    fn read_exact_review_as_root(
        &self,
        requester: &str,
        delegation: &str,
        attempt: u32,
        result_id: &str,
    ) -> Result<(ReviewAttemptSnapshot, String), ApiError> {
        if attempt == 0 || result_id.trim().is_empty() {
            return Err(ApiError::bad_request(
                "exact review reads require a positive submissionAttempt and resultId",
            ));
        }
        let (requester_project, current) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let project = review_requester_project_locked(&inner, requester)?;
            let current = inner
                .find_delegation_index(delegation)
                .map(|i| inner.delegations[i].clone());
            if let Some(record) = current.as_ref() {
                if record.mode != DelegationMode::Reviewer {
                    return Err(ApiError::not_found("review result is unavailable"));
                }
                // Mutable legacy facts cannot override the selected archive's
                // stamped original project. Only immutable commissioning data
                // can reject the caller before the snapshot is authenticated.
                if let Some(original) = record.original_project_id.as_deref() {
                    if project != original {
                        return Err(ApiError::not_found("review result is unavailable"));
                    }
                }
            }
            (project, current)
        };
        let child = current
            .as_ref()
            .map(|record| record.child_session_id.clone())
            .or_else(|| {
                let inner = self.inner.lock().expect("state mutex poisoned");
                let mut children = inner.sessions.iter().filter(|record| {
                    record.is_local_session()
                        && record.session.parent_delegation_id.as_deref() == Some(delegation)
                });
                let first = children.next().map(|record| record.session.id.clone());
                if children.next().is_none() {
                    first
                } else {
                    None
                }
            });
        let records = self.review_custody_rows_read_only(child.as_deref(), delegation)?;
        if records.is_empty() {
            if let Some(record) = current.as_ref() {
                let inner = self.inner.lock().expect("state mutex poisoned");
                if review_original_project_locked(&inner, record).is_none() {
                    return Err(ApiError::conflict("project_basis_missing"));
                }
                if !delegation_is_terminal(record.status) {
                    return Err(ApiError::conflict(
                        "review_result_pending: attempt is pending, held, or unpromoted; no confirmed publication",
                    ));
                }
            }
            return Err(ApiError::not_found(
                "review attempt has no confirmed publication",
            ));
        }
        let key = self
            .mailbox_store
            .review_attempt_auth_key(false)
            .map_err(mailbox_api_error)?
            .ok_or_else(review_attempt_corrupt)?;
        for row in &records {
            // A damaged later publication cannot revoke an earlier exact id.
            let Ok(slot) = decode_review_value::<ReviewCustodySlot>(&row.body, &key) else {
                continue;
            };
            let Some(candidate) = slot.candidate.as_ref() else {
                continue;
            };
            if review_candidate_id(candidate)? != result_id {
                continue;
            }
            if slot.delegation_id != delegation
                || slot.submission_attempt != attempt
                || row.sender_session_id != slot.child_session_id
            {
                return Err(ApiError::not_found(
                    "review result is unavailable for this attempt",
                ));
            }
            let body = serde_json::to_string(candidate).map_err(|_| review_attempt_corrupt())?;
            let snapshot: ReviewAttemptSnapshot = decode_review_value(&body, &key)?;
            let original_project = snapshot
                .original_project_id
                .clone()
                .or_else(|| {
                    if snapshot.project_basis_recorded {
                        return None;
                    }
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    current
                        .as_ref()
                        .filter(|record| {
                            record.parent_session_id == snapshot.parent_session_id
                                && record.child_session_id == snapshot.child_session_id
                        })
                        .and_then(|record| review_original_project_locked(&inner, record))
                        .map(str::to_owned)
                })
                .ok_or_else(|| ApiError::conflict("project_basis_missing"))?;
            if original_project != requester_project {
                return Err(ApiError::not_found("review result is unavailable"));
            }
            if current
                .as_ref()
                .and_then(|record| record.original_project_id.as_deref())
                .is_some_and(|project| project != original_project)
                || current.as_ref().is_some_and(|record| {
                    record.project_basis_recorded
                        && record.original_project_id != snapshot.original_project_id
                })
            {
                return Err(review_attempt_corrupt());
            }
            decode_review_slots_with_chain(
                std::slice::from_ref(row),
                &snapshot.parent_session_id,
                delegation,
                &snapshot.child_session_id,
                &snapshot.write_policy,
                &key,
                false,
            )?;
            if !slot
                .publication
                .as_ref()
                .is_some_and(|proof| proof.result_id == result_id)
            {
                return Err(ApiError::conflict(
                    "review_result_pending: requested candidate has no confirmed publication",
                ));
            }
            if snapshot.provenance.submission != "validated" {
                return Err(ApiError::conflict(
                    "review_result_unvalidated: original structured submission is missing or quarantined",
                ));
            }
            let inner = self.inner.lock().expect("state mutex poisoned");
            if review_requester_project_locked(&inner, requester)? != requester_project {
                return Err(ApiError::not_found("review result is unavailable"));
            }
            return Ok((snapshot, result_id.to_owned()));
        }
        Err(ApiError::conflict(
            "retained review result identity does not match a confirmed publication; history may be missing or quarantined",
        ))
    }

    fn review_attempt_authority(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
    ) -> Result<(String, DelegationWritePolicy, u32), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let index = find_parent_delegation_index_locked(&inner, parent, delegation)?;
        let record = &inner.delegations[index];
        if attempt == 0 {
            return Err(review_legacy_identity_error());
        }
        if record.mode != DelegationMode::Reviewer
            || attempt > record.review_result_submission_attempt
        {
            return Err(ApiError::not_found(
                "review submission attempt is unavailable",
            ));
        }
        Ok((
            record.child_session_id.clone(),
            record.write_policy.clone(),
            record.review_result_submission_attempt,
        ))
    }

    // Caller owns the existing recovery guard. No StateInner lock spans I/O.
    pub(crate) fn review_custody_rows(
        &self,
        child: &str,
        delegation: &str,
    ) -> Result<Vec<MailboxIdempotencyRecord>, ApiError> {
        let records = self.review_custody_rows_read_only(Some(child), delegation)?;
        for record in &records {
            if record.dispatch_outcome.is_none() {
                self.mailbox_store
                    .record_initial_dispatch_outcome(&record.message_id, "durableButNotWoken")
                    .map_err(mailbox_api_error)?;
            }
        }
        Ok(records)
    }

    pub(crate) fn review_custody_rows_read_only(
        &self,
        child: Option<&str>,
        delegation: &str,
    ) -> Result<Vec<MailboxIdempotencyRecord>, ApiError> {
        let connection = self.mailbox_store.connection().map_err(mailbox_api_error)?;
        review_slot_rows_on(&connection, child, delegation).map_err(mailbox_api_error)
    }

    pub(crate) fn read_retained_review_attempt(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
    ) -> Result<Option<(ReviewAttemptSnapshot, String)>, ApiError> {
        self.read_review_publication(parent, delegation, attempt, None)
    }

    /// Parent-only discovery through the existing bounded authenticated custody
    /// reader. This neither captures a cut nor finalizes dispatch metadata.
    pub(crate) fn retained_review_attempt_identities(
        &self,
        parent: &str,
        delegation: &str,
    ) -> Result<Vec<RetainedReviewAttemptIdentity>, ApiError> {
        let (child, policy) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = find_parent_delegation_index_locked(&inner, parent, delegation)?;
            let record = &inner.delegations[index];
            if record.mode != DelegationMode::Reviewer {
                return Ok(Vec::new());
            }
            (record.child_session_id.clone(), record.write_policy.clone())
        };
        let rows = self.review_custody_rows_read_only(Some(&child), delegation)?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let key = self
            .mailbox_store
            .review_attempt_auth_key(false)
            .map_err(mailbox_api_error)?
            .ok_or_else(review_attempt_corrupt)?;
        let slots = decode_review_slots(&rows, parent, delegation, &child, &policy, &key)?;
        let mut published = slots
            .into_iter()
            .filter_map(|slot| {
                slot.publication
                    .map(|proof| (slot.submission_attempt, proof.ordinal, proof.result_id))
            })
            .collect::<Vec<_>>();
        published.sort_by_key(|(attempt, ordinal, _)| (*attempt, *ordinal));
        Ok(published
            .into_iter()
            .map(
                |(submission_attempt, _, result_id)| RetainedReviewAttemptIdentity {
                    submission_attempt,
                    result_id,
                },
            )
            .collect())
    }

    pub(crate) fn read_review_publication(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
        expected_id: Option<&str>,
    ) -> Result<Option<(ReviewAttemptSnapshot, String)>, ApiError> {
        let (child, policy, _) = self.review_attempt_authority(parent, delegation, attempt)?;
        // Pinned immutable reads do not join retention/recovery ownership.
        // Unpinned internal selection retains its existing serialization.
        let _owner = expected_id.is_none().then(|| {
            self.mailbox_store
                .delegation_review_recovery_guard
                .lock()
                .expect("delegation review recovery guard mutex poisoned")
        });
        let records = self.review_custody_rows_read_only(Some(&child), delegation)?;
        if records.is_empty() {
            return Ok(None);
        }
        let key = self
            .mailbox_store
            .review_attempt_auth_key(false)
            .map_err(mailbox_api_error)?
            .ok_or_else(review_attempt_corrupt)?;
        let slots = if expected_id.is_some() {
            // A later damaged row cannot revoke an earlier independently
            // authenticated publication. Exact-id reads never substitute a
            // different version; unpinned selection still validates the chain.
            let mut verified = Vec::new();
            for record in &records {
                if let Ok(mut slot) = decode_review_slots_with_chain(
                    std::slice::from_ref(record),
                    parent,
                    delegation,
                    &child,
                    &policy,
                    &key,
                    false,
                ) {
                    verified.append(&mut slot);
                }
            }
            verified
        } else {
            decode_review_slots(&records, parent, delegation, &child, &policy, &key)?
        };
        let selected = slots
            .iter()
            .filter(|slot| {
                slot.submission_attempt == attempt
                    && slot
                        .publication
                        .as_ref()
                        .is_some_and(|proof| expected_id.is_none_or(|id| proof.result_id == id))
            })
            .max_by_key(|slot| {
                slot.publication
                    .as_ref()
                    .expect("confirmed selection")
                    .ordinal
            });
        let Some(slot) = selected else {
            return Ok(None);
        };
        let snapshot = decode_review_value(
            &serde_json::to_string(slot.candidate.as_ref().expect("confirmed candidate"))
                .map_err(|_| review_attempt_corrupt())?,
            &key,
        )?;
        Ok(Some((
            snapshot,
            slot.publication
                .as_ref()
                .expect("confirmed selection")
                .result_id
                .clone(),
        )))
    }

    fn capture_review_semantic_cut(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
    ) -> Result<ReviewAttemptSnapshot, ApiError> {
        let (cut, normalized_result, raw_output) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = find_parent_delegation_index_locked(&inner, parent, delegation)?;
            let record = &inner.delegations[index];
            if record.mode != DelegationMode::Reviewer
                || record.review_result_submission_attempt != attempt
                || !delegation_is_terminal(record.status)
                || record.result.is_none()
            {
                return Err(ApiError::not_found(
                    "review attempt was not retained; no historical transcript reconstruction is available",
                ));
            }
            if attempt == 0 {
                return Err(review_legacy_identity_error());
            }
            if attempt > MAX_RETAINED_REVIEW_ATTEMPTS {
                return Err(review_capacity_error());
            }
            let raw = if delegation_result_output_is_summary_only(record) {
                None
            } else {
                inner
                    .find_session_index(&record.child_session_id)
                    .and_then(|i| {
                        delegation_child_authoritative_output_for_delegation(
                            &inner.sessions[i].session,
                            record,
                        )
                    })
                    .map(str::to_owned)
            };
            let normalized = delegation_result_for_record_in_state(&inner, record)
                .map(|result| result.into_owned())
                .unwrap_or_else(|| {
                    record
                        .result
                        .as_deref()
                        .expect("checked terminal result")
                        .clone()
                });
            (record.clone(), normalized, raw)
        };
        let submission = self
            .mailbox_store
            .read_idempotent_message(
                &cut.child_session_id,
                &delegation_review_result_idempotency_key(delegation, attempt),
            )
            .map_err(mailbox_api_error)?;
        let valid = submission.as_ref().is_some_and(|record| {
            validated_review_submission_envelope(
                record,
                parent,
                &cut.child_session_id,
                delegation,
                attempt,
            )
            .is_ok()
        });
        let confirmed_no_output = (delegation_uses_transcript_completeness_provenance(&cut)
            && cut.attempt.failed_without_output)
            .then_some(true);
        let structured_result_promoted = (cut.status == DelegationStatus::Failed).then_some(
            cut.review_result_schema_version == Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION),
        );
        let original_output_unavailable = cut.attempt.original_output_unavailable.then_some(true);
        Ok(ReviewAttemptSnapshot {
            project_basis_recorded: true,
            original_project_id: {
                let inner = self.inner.lock().expect("state mutex poisoned");
                review_original_project_locked(&inner, &cut).map(str::to_owned)
            },
            schema_version: 1,
            kind: REVIEW_ATTEMPT_TOPIC.to_owned(),
            parent_session_id: parent.to_owned(),
            delegation_id: delegation.to_owned(),
            child_session_id: cut.child_session_id,
            submission_attempt: attempt,
            write_policy: cut.write_policy,
            result: normalized_result,
            provenance: ReviewAttemptProvenance {
                submission: if valid {
                    "validated"
                } else if submission.is_some() {
                    "corrupt"
                } else {
                    "missing"
                }
                .to_owned(),
                submission_message_id: submission.as_ref().map(|record| record.message_id.clone()),
                raw_output_available: raw_output.is_some(),
            },
            confirmed_no_output,
            structured_result_promoted,
            original_output_unavailable,
            original_submission_body: submission.map(|record| record.body),
            raw_output,
        })
    }

    fn write_new_review_slot(&self, slot: &ReviewCustodySlot, key: &str) -> Result<(), ApiError> {
        let body = encode_review_value(slot, key)?;
        if body.len() > MAX_MAILBOX_BODY_BYTES {
            return Err(ApiError::conflict(
                "complete review candidate plus publication proof exceeds 256 KiB",
            ));
        }
        self.mailbox_store
            .append_review_custody_slot(
                &MailboxAppendInput {
                    sender_session_id: slot.child_session_id.clone(),
                    sender_name: slot.child_session_id.clone(),
                    target_session_id: slot.parent_session_id.clone(),
                    target_name: slot.parent_session_id.clone(),
                    body,
                    idempotency_key: review_attempt_key(&slot.delegation_id, slot.slot),
                    topic: Some(REVIEW_ATTEMPT_TOPIC.to_owned()),
                    state_stamp: Some(format!("{}:{}", slot.delegation_id, slot.slot)),
                },
                &slot.delegation_id,
            )
            .map_err(mailbox_api_error)
    }

    pub(crate) fn retain_review_attempt(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
    ) -> Result<(ReviewAttemptSnapshot, String), ApiError> {
        Ok(self
            .retain_review_attempt_inner(parent, delegation, attempt, false)?
            .expect("unconditional retention returns its publication"))
    }

    /// `only_if_unpublished` is the parent packet's mode: inside the owner
    /// guard and before any capture, it returns `None` when the attempt is no
    /// longer the terminal current one or already has a confirmed
    /// publication, so a cut that changed after the packet's unguarded check
    /// never publishes a second version. Other callers keep the existing
    /// semantics, including a new version for a changed cut.
    fn retain_review_attempt_inner(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
        only_if_unpublished: bool,
    ) -> Result<Option<(ReviewAttemptSnapshot, String)>, ApiError> {
        let (child, policy, current_attempt) =
            self.review_attempt_authority(parent, delegation, attempt)?;
        if attempt < current_attempt {
            if only_if_unpublished {
                return Ok(None);
            }
            return self.read_retained_review_attempt(parent, delegation, attempt)?
                .map(Some)
                .ok_or_else(|| ApiError::not_found("review attempt was not retained; no historical transcript reconstruction is available"));
        }
        // Recovery and the existing terminal refresh precede any current cut.
        // Pinned historical reads take read_review_publication instead.
        self.recover_durable_delegation_review_submission(&child)?;
        self.get_delegation(parent, delegation)?;
        // The cut and its later rechecks compare the child's raw output under
        // the state lock; a finished child's window is made resident first.
        let _cold_window_pin = self.hydrate_cold_session_window(&child)?;
        #[cfg(test)]
        if only_if_unpublished
            && let Some(hook) =
                TEST_REVIEW_PACKET_BEFORE_OWNER_GUARD.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        let _owner = self
            .mailbox_store
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        if only_if_unpublished
            && !self
                .review_attempt_still_unpublished(parent, delegation, &child, &policy, attempt)?
        {
            return Ok(None);
        }
        let snapshot = self.capture_review_semantic_cut(parent, delegation, attempt)?;
        let key = self
            .mailbox_store
            .review_attempt_auth_key(true)
            .map_err(mailbox_api_error)?
            .ok_or_else(review_attempt_corrupt)?;
        let candidate: SignedReviewAttempt =
            serde_json::from_str(&encode_review_value(&snapshot, &key)?)
                .map_err(|_| review_attempt_corrupt())?;
        let id = review_candidate_id(&candidate)?;
        let mut records = self.review_custody_rows(&child, delegation)?;
        let mut slots = decode_review_slots(&records, parent, delegation, &child, &policy, &key)?;
        let already_confirmed = slots.iter().any(|slot| {
            slot.publication
                .as_ref()
                .is_some_and(|proof| proof.result_id == id)
        });
        if let Some(index) = slots
            .iter()
            .position(|slot| slot.candidate.is_some() && slot.publication.is_none())
        {
            let old = &slots[index];
            let retire_orphaned_future = if old.submission_attempt > attempt {
                // Under `delegation_review_recovery_guard`, only retire an
                // unpublished future-attempt candidate when it is explained by
                // a crash before write-behind persisted that attempt's rearm:
                // live state must still match terminal `attempt`, and
                // coordination storage must hold a validated durable review
                // submission for `old.submission_attempt` matching the
                // candidate's recorded submission message ID. Unexplained
                // future pending state stays refused with 409 untouched.
                let live_matches_snapshot = {
                    let inner = self.inner.lock().expect("state mutex poisoned");
                    review_snapshot_matches_inner(&inner, &snapshot)
                };
                let old_candidate = old.candidate.as_ref().expect("pending candidate");
                let old_body =
                    serde_json::to_string(old_candidate).map_err(|_| review_attempt_corrupt())?;
                let old_snapshot: ReviewAttemptSnapshot = decode_review_value(&old_body, &key)?;
                let durable_submission = self
                    .mailbox_store
                    .read_idempotent_message(
                        &child,
                        &delegation_review_result_idempotency_key(
                            delegation,
                            old.submission_attempt,
                        ),
                    )
                    .map_err(mailbox_api_error)?;
                let explained_by_durable_submission =
                    durable_submission.as_ref().is_some_and(|record| {
                        old_snapshot.provenance.submission == "validated"
                            && old_snapshot.provenance.submission_message_id.as_deref()
                                == Some(record.message_id.as_str())
                            && validated_review_submission_envelope(
                                record,
                                parent,
                                &child,
                                delegation,
                                old.submission_attempt,
                            )
                            .is_ok()
                    });
                if !live_matches_snapshot || !explained_by_durable_submission {
                    return Err(ApiError::conflict(
                        "a future review attempt owns the unpublished candidate; no custody was changed",
                    ));
                }
                true
            } else {
                false
            };
            if retire_orphaned_future || old.submission_attempt < attempt || already_confirmed {
                if review_candidate_id(old.candidate.as_ref().expect("pending candidate"))? == id {
                    return Err(review_attempt_corrupt());
                }
                // Failed recuts stay charged to their original attempt, and
                // orphaned future unpublished candidates are retired without
                // releasing their slot. Clearing only the unpublished payload
                // keeps them from blocking retention or the next attempt's
                // protected first-capture reservation.
                let mut cleared = old.clone();
                cleared.candidate = None;
                cleared.publication = None;
                self.mailbox_store.replace_review_custody_slot(
                    &records[index],
                    old,
                    &cleared,
                    &policy,
                    &key,
                    review_publication_head(&slots).map(|head| head.result_id.as_str()),
                )?;
                records = self.review_custody_rows(&child, delegation)?;
                slots = decode_review_slots(&records, parent, delegation, &child, &policy, &key)?;
            }
        }
        if already_confirmed {
            return Ok(Some((snapshot, id)));
        }
        let head = review_publication_head(&slots);
        let predecessor = head.map(|head| head.result_id.clone());
        let ordinal = head.map_or(1, |head| head.ordinal + 1);
        let pending = slots
            .iter()
            .position(|slot| slot.candidate.is_some() && slot.publication.is_none());
        let reserved = slots
            .iter()
            .position(|slot| slot.candidate.is_none() && slot.submission_attempt == attempt);
        let index = if let Some(index) = pending.or(reserved) {
            if slots[index].submission_attempt != attempt {
                return Err(ApiError::conflict(
                    "another review attempt owns the unpublished candidate; no custody was changed",
                ));
            }
            index
        } else {
            if slots.len() >= MAX_RETAINED_REVIEW_ATTEMPTS as usize {
                return Err(review_capacity_error());
            }
            let slot = ReviewCustodySlot {
                schema_version: 1,
                kind: REVIEW_CUSTODY_SLOT_KIND.to_owned(),
                parent_session_id: parent.to_owned(),
                delegation_id: delegation.to_owned(),
                child_session_id: child.clone(),
                slot: slots.len() as u32 + 1,
                submission_attempt: attempt,
                candidate: None,
                publication: None,
            };
            self.write_new_review_slot(&slot, &key)?;
            records = self.review_custody_rows(&child, delegation)?;
            slots = decode_review_slots(&records, parent, delegation, &child, &policy, &key)?;
            slots
                .iter()
                .position(|saved| saved.slot == slot.slot)
                .expect("new reservation read back")
        };
        let old = slots[index].clone();
        let mut pending = old.clone();
        pending.candidate = Some(candidate);
        pending.publication = None;
        let mut confirmed = pending.clone();
        confirmed.publication = Some(ReviewPublicationProof {
            result_id: id.clone(),
            predecessor_result_id: predecessor.clone(),
            ordinal,
        });
        if encode_review_value(&confirmed, &key)?.len() > MAX_MAILBOX_BODY_BYTES {
            return Err(ApiError::conflict(
                "complete review candidate plus publication proof exceeds 256 KiB",
            ));
        }
        let pending_body = self.mailbox_store.replace_review_custody_slot(
            &records[index],
            &old,
            &pending,
            &policy,
            &key,
            predecessor.as_deref(),
        )?;
        #[cfg(test)]
        let lost_reply = TEST_REVIEW_ATTEMPT_AFTER_APPEND
            .with(|slot| slot.borrow_mut().take())
            .is_some_and(|hook| hook());
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !review_snapshot_matches_inner(&inner, &snapshot) {
                return Err(ApiError::conflict(
                    "review terminal cut changed while retention was being committed; no follow-up was admitted",
                ));
            }
        }
        #[cfg(test)]
        if let Some(hook) =
            TEST_REVIEW_CUSTODY_AFTER_CUT_VALIDATION.with(|slot| slot.borrow_mut().take())
        {
            hook();
        }
        records[index].body = pending_body;
        self.mailbox_store.replace_review_custody_slot(
            &records[index],
            &pending,
            &confirmed,
            &policy,
            &key,
            predecessor.as_deref(),
        )?;
        // The exact authenticated publication is now durable even if a reply is lost.
        #[cfg(test)]
        if lost_reply {
            let rows = self.review_custody_rows(&child, delegation)?;
            let saved = decode_review_slots(&rows, parent, delegation, &child, &policy, &key)?;
            if !saved.iter().any(|slot| {
                slot.publication
                    .as_ref()
                    .is_some_and(|proof| proof.result_id == id)
            }) {
                return Err(ApiError::internal(
                    "review publication commit is unconfirmed",
                ));
            }
        }
        Ok(Some((snapshot, id)))
    }

    #[cfg(test)]
    pub(crate) fn reserve_next_review_capture(
        &self,
        snapshot: &ReviewAttemptSnapshot,
    ) -> Result<String, ApiError> {
        self.reserve_next_review_capture_for_followup(snapshot)
            .map(|reserved| reserved.capture_key)
    }

    pub(crate) fn reserve_next_review_capture_for_followup(
        &self,
        snapshot: &ReviewAttemptSnapshot,
    ) -> Result<ReservedReviewCapture, ApiError> {
        let _owner = self
            .mailbox_store
            .delegation_review_recovery_guard
            .lock()
            .expect("delegation review recovery guard mutex poisoned");
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !review_snapshot_matches_inner(&inner, snapshot) {
                return Err(ApiError::conflict(
                    "review terminal cut changed before reserving the next capture",
                ));
            }
        }
        let key = self
            .mailbox_store
            .review_attempt_auth_key(false)
            .map_err(mailbox_api_error)?
            .ok_or_else(review_attempt_corrupt)?;
        let rows = self.review_custody_rows(&snapshot.child_session_id, &snapshot.delegation_id)?;
        let slots = decode_review_slots(
            &rows,
            &snapshot.parent_session_id,
            &snapshot.delegation_id,
            &snapshot.child_session_id,
            &snapshot.write_policy,
            &key,
        )?;
        let max_occupied_submission = {
            let connection = self.mailbox_store.connection().map_err(mailbox_api_error)?;
            max_occupied_delegation_review_submission_attempt_on(
                &connection,
                &snapshot.child_session_id,
                &snapshot.delegation_id,
            )
            .map_err(mailbox_api_error)?
            .unwrap_or(0)
        };
        let max_captured_slot = slots
            .iter()
            .filter(|slot| slot.candidate.is_some())
            .map(|slot| slot.submission_attempt)
            .max()
            .unwrap_or(0);
        let next = snapshot
            .submission_attempt
            .max(max_occupied_submission)
            .max(max_captured_slot)
            .checked_add(1)
            .filter(|next| *next <= MAX_RETAINED_REVIEW_ATTEMPTS)
            .ok_or_else(review_capacity_error)?;
        if let Some(slot) = slots.iter().find(|slot| slot.submission_attempt == next) {
            if slot.candidate.is_some() {
                return Err(ApiError::conflict(
                    "the next attempt already owns a captured slot; stale follow-up reservation was refused",
                ));
            }
            return Ok(ReservedReviewCapture {
                next_submission_attempt: next,
                capture_key: review_attempt_key(&snapshot.delegation_id, slot.slot),
            });
        }
        if slots.len() >= MAX_RETAINED_REVIEW_ATTEMPTS as usize {
            return Err(review_capacity_error());
        }
        let slot = ReviewCustodySlot {
            schema_version: 1,
            kind: REVIEW_CUSTODY_SLOT_KIND.to_owned(),
            parent_session_id: snapshot.parent_session_id.clone(),
            delegation_id: snapshot.delegation_id.clone(),
            child_session_id: snapshot.child_session_id.clone(),
            slot: slots.len() as u32 + 1,
            submission_attempt: next,
            candidate: None,
            publication: None,
        };
        self.write_new_review_slot(&slot, &key)?;
        Ok(ReservedReviewCapture {
            next_submission_attempt: next,
            capture_key: review_attempt_key(&snapshot.delegation_id, slot.slot),
        })
    }

    /// Reads only: no recovery, retention or lifecycle work runs here.
    fn refuse_attempt_only_read_by_eligible_root(
        &self,
        requester: &str,
        delegation: &str,
    ) -> Result<(), ApiError> {
        let (record, requester_project, recorded_project) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_delegation_index(delegation) else {
                return Ok(());
            };
            let record = inner.delegations[index].clone();
            if record.parent_session_id == requester || record.mode != DelegationMode::Reviewer {
                return Ok(());
            }
            let Ok(requester_project) = review_requester_project_locked(&inner, requester) else {
                return Ok(());
            };
            let recorded = review_original_project_locked(&inner, &record).map(str::to_owned);
            (record, requester_project, recorded)
        };
        // The same project authority as the exact read: immutable
        // commissioning data first, then a stamped archive snapshot. Live
        // session facts decide only a legacy record that has neither, so a
        // later move of its parent and child cannot redirect the diagnostic.
        let original = if record.project_basis_recorded || record.original_project_id.is_some() {
            recorded_project
        } else {
            match self.stamped_archive_project(&record) {
                Ok(Some(stamped)) => stamped,
                Ok(None) => recorded_project,
                Err(()) => return Ok(()),
            }
        };
        if original.as_deref() != Some(requester_project.as_str()) {
            return Ok(());
        }
        Err(ApiError::bad_request(
            "exact_identity_required: a root other than the parent reads an original review \
             only by its exact submissionAttempt and resultId; obtain both from the parent's \
             compact termal_get_session_result packet under retainedReviewAttempts, then \
             pin them on every packet and output-page read",
        ))
    }

    /// The original project stamped in an authenticated archive snapshot of
    /// this delegation: `Ok(Some(project))` when a snapshot records its basis
    /// (`None` inside meaning recorded without a project), `Ok(None)` when no
    /// snapshot carries a stamp, and `Err(())` when custody cannot be read.
    /// Read-only; damaged rows are skipped, as in the exact read.
    fn stamped_archive_project(
        &self,
        record: &DelegationRecord,
    ) -> Result<Option<Option<String>>, ()> {
        let rows = self
            .review_custody_rows_read_only(Some(record.child_session_id.as_str()), &record.id)
            .map_err(|_| ())?;
        if rows.is_empty() {
            return Ok(None);
        }
        let Some(key) = self
            .mailbox_store
            .review_attempt_auth_key(false)
            .map_err(|_| ())?
        else {
            return Err(());
        };
        for row in &rows {
            let Ok(slot) = decode_review_value::<ReviewCustodySlot>(&row.body, &key) else {
                continue;
            };
            let Some(candidate) = slot.candidate.as_ref() else {
                continue;
            };
            if slot.delegation_id != record.id || row.sender_session_id != slot.child_session_id {
                continue;
            }
            let Ok(body) = serde_json::to_string(candidate) else {
                continue;
            };
            let Ok(snapshot) = decode_review_value::<ReviewAttemptSnapshot>(&body, &key) else {
                continue;
            };
            if snapshot.parent_session_id != record.parent_session_id
                || snapshot.child_session_id != record.child_session_id
            {
                continue;
            }
            if snapshot.project_basis_recorded || snapshot.original_project_id.is_some() {
                return Ok(Some(snapshot.original_project_id));
            }
        }
        Ok(None)
    }

    fn resolve_review_selection(
        &self,
        parent: &str,
        delegation: &str,
        attempt: u32,
        id: Option<&str>,
    ) -> Result<(ReviewAttemptSnapshot, String), ApiError> {
        if let Some(id) = id {
            let is_parent = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                inner
                    .find_delegation_index(delegation)
                    .is_some_and(|i| inner.delegations[i].parent_session_id == parent)
            };
            if !is_parent {
                return self.read_exact_review_as_root(parent, delegation, attempt, id);
            }
            return self
                .read_review_publication(parent, delegation, attempt, Some(id))?
                .ok_or_else(|| {
                    ApiError::conflict(
                        "retained review result identity does not match a confirmed publication",
                    )
                });
        }
        // Attempt-only selection is the parent's. An eligible root of the
        // original project that omits the result identity is told what it
        // must supply; anyone else keeps the parent lookup's plain 404, so
        // existence never leaks to a foreign or ineligible caller.
        self.refuse_attempt_only_read_by_eligible_root(parent, delegation)?;
        // Internal custody must match the actual cut being cleared. Explicit
        // API selection instead returns the latest confirmed version, even if
        // the current semantic cut has returned to an older published value.
        self.retain_review_attempt(parent, delegation, attempt)?;
        self.read_retained_review_attempt(parent, delegation, attempt)?
            .ok_or_else(|| ApiError::not_found("review attempt has no confirmed publication"))
    }

    /// The parent's compact packet lists the terminal current attempt too.
    /// A completed or failed reviewer's current attempt is published here,
    /// as an explicit attempt-only read publishes it, only when discovery
    /// found no confirmed publication for that attempt; a confirmed attempt
    /// takes no capture. That check is repeated inside the owner guard before
    /// any capture (retain_review_attempt_inner), so a publication confirmed
    /// in between, even of a changed cut, is listed and never duplicated.
    /// get_delegation_result itself publishes nothing, so internal result
    /// reads and unselected output paging take no capture. `parent` is the
    /// record's canonical parent id (get_delegation_result_selected). The
    /// state lock covers only the mode and status reads; custody and capture
    /// I/O run off that lock. A failure is reported in
    /// retainedReviewAttemptsError while the current result stays served.
    pub(crate) fn publish_terminal_review_for_packet(
        &self,
        parent: &str,
        delegation: &str,
        packet: &mut DelegationResultResponse,
    ) {
        let Some(attempt) = packet.submission_attempt.filter(|attempt| *attempt > 0) else {
            return;
        };
        if packet.retained_review_attempts_error.is_some() || !self.review_attempt_storage_enabled()
        {
            return;
        }
        let listed = packet
            .retained_review_attempts
            .iter()
            .any(|identity| identity.submission_attempt == attempt);
        let (key, record_identity, remembered) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Ok(index) = find_parent_delegation_index_locked(&inner, parent, delegation) else {
                return;
            };
            let record = &inner.delegations[index];
            let key = (record.parent_session_id.clone(), record.id.clone(), attempt);
            let identity = review_packet_record_identity(record);
            let current = record.review_result_submission_attempt;
            let terminal =
                record.mode == DelegationMode::Reviewer && terminal_review_attempt(record, attempt);
            // Of this delegation's remembered failures, only the current
            // attempt's survives, and only while the record is unchanged; a
            // published attempt keeps none.
            inner.review_packet_retention_failures.retain(
                |(entry_parent, entry_delegation, entry_attempt), failure| {
                    *entry_parent != key.0
                        || *entry_delegation != key.1
                        || (*entry_attempt == current
                            && failure.record == identity
                            && !(listed && *entry_attempt == attempt))
                },
            );
            if listed || !terminal {
                return;
            }
            let remembered = inner
                .review_packet_retention_failures
                .get(&key)
                .map(|failure| failure.error.clone());
            (key, identity, remembered)
        };
        // A failure that persists is retried once per change of the
        // delegation record, not on every poll; overlapping reads may each
        // attempt once. An explicit attempt-only read still retries at once.
        if let Some(error) = remembered {
            packet.retained_review_attempts_error = Some(error);
            return;
        }
        let discovered = self
            .retain_review_attempt_inner(parent, delegation, attempt, true)
            .and_then(|_| self.retained_review_attempt_identities(parent, delegation));
        {
            // This read answers only for the record it was seen at. It
            // remembers a failure while the delegation, parent and record
            // are unchanged, and removes only an entry for that same record:
            // a newer read's failure for a changed record stays remembered.
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let unchanged = find_parent_delegation_index_locked(&inner, parent, delegation)
                .is_ok_and(|index| {
                    review_packet_record_identity(&inner.delegations[index]) == record_identity
                });
            match &discovered {
                Err(error) if unchanged => {
                    inner.review_packet_retention_failures.insert(
                        key,
                        ReviewPacketRetentionFailure {
                            record: record_identity,
                            error: error.message.clone(),
                        },
                    );
                }
                _ => {
                    if inner
                        .review_packet_retention_failures
                        .get(&key)
                        .is_some_and(|failure| failure.record == record_identity)
                    {
                        inner.review_packet_retention_failures.remove(&key);
                    }
                }
            }
        }
        match discovered {
            Ok(identities) => packet.retained_review_attempts = identities,
            Err(error) => packet.retained_review_attempts_error = Some(error.message),
        }
    }

    /// Under the owner guard: whether `attempt` is still the delegation's
    /// terminal current attempt with no confirmed publication. The state
    /// lock covers only the status read; custody is read off it.
    fn review_attempt_still_unpublished(
        &self,
        parent: &str,
        delegation: &str,
        child: &str,
        policy: &DelegationWritePolicy,
        attempt: u32,
    ) -> Result<bool, ApiError> {
        let terminal = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = find_parent_delegation_index_locked(&inner, parent, delegation)?;
            terminal_review_attempt(&inner.delegations[index], attempt)
        };
        if !terminal {
            return Ok(false);
        }
        let rows = self.review_custody_rows_read_only(Some(child), delegation)?;
        if rows.is_empty() {
            return Ok(true);
        }
        let key = self
            .mailbox_store
            .review_attempt_auth_key(false)
            .map_err(mailbox_api_error)?
            .ok_or_else(review_attempt_corrupt)?;
        let slots = decode_review_slots(&rows, parent, delegation, child, policy, &key)?;
        Ok(!slots
            .iter()
            .any(|slot| slot.submission_attempt == attempt && slot.publication.is_some()))
    }

    pub(crate) fn get_delegation_result_selected(
        &self,
        parent: &str,
        delegation: &str,
        selection: &DelegationResultSelection,
    ) -> Result<DelegationResultResponse, ApiError> {
        // Custody is written and validated against the record's canonical
        // parent id, while the lookup also accepts surrounding whitespace.
        // Resolve it once, before either branch, and use only that value. A
        // caller that is not the parent keeps its own id: the exact-id read
        // then serves it as a root, never as the parent.
        let canonical_parent = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            find_parent_delegation_index_locked(&inner, parent, delegation)
                .map(|index| inner.delegations[index].parent_session_id.clone())
        };
        let Some(attempt) = selection.submission_attempt else {
            if selection.result_id.is_some() {
                return Err(ApiError::bad_request("resultId requires submissionAttempt"));
            }
            let parent = canonical_parent?;
            let mut packet = self.get_delegation_result(&parent, delegation)?;
            self.publish_terminal_review_for_packet(&parent, delegation, &mut packet);
            return Ok(packet);
        };
        let parent = canonical_parent.as_deref().unwrap_or(parent);
        let (snapshot, id) = self.resolve_review_selection(
            parent,
            delegation,
            attempt,
            selection.result_id.as_deref(),
        )?;
        if selection
            .result_id
            .as_ref()
            .is_some_and(|expected| expected != &id)
        {
            return Err(ApiError::conflict(
                "retained review result identity does not match",
            ));
        }
        let revision = self.inner.lock().expect("state mutex poisoned").revision;
        let (result, provenance) = normalize_retained_review_attempt_delivery(&snapshot);
        Ok(DelegationResultResponse {
            retained_review_attempts: Vec::new(),
            retained_review_attempts_error: None,
            review_attempt_state: Some(self.review_attempt_read_state(&snapshot, &id)),
            revision,
            result,
            submission_attempt: Some(attempt),
            result_id: Some(id),
            review_attempt_provenance: Some(provenance),
            acceptance_evaluation: None,
            server_instance_id: self.server_instance_id.clone(),
        })
    }

    pub(crate) fn get_delegation_result_output_selected(
        &self,
        parent: &str,
        delegation: &str,
        offset: usize,
        limit: usize,
        selection: &DelegationResultSelection,
    ) -> Result<DelegationResultOutputResponse, ApiError> {
        validate_delegation_result_output_page(limit)?;
        if selection.submission_attempt.is_none() {
            if selection.result_id.is_some() {
                return Err(ApiError::bad_request("resultId requires submissionAttempt"));
            }
            // Unpinned default preserves its documented current-attempt view.
            // It does not advertise immutable output or a result identity.
            return self.get_delegation_result_output(parent, delegation, offset, limit);
        }
        let attempt = selection
            .submission_attempt
            .expect("explicit selector checked");
        // The same canonical parent as get_delegation_result_selected uses.
        let canonical_parent = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            find_parent_delegation_index_locked(&inner, parent, delegation)
                .ok()
                .map(|index| inner.delegations[index].parent_session_id.clone())
        };
        let parent = canonical_parent.as_deref().unwrap_or(parent);
        let (snapshot, id) = self.resolve_review_selection(
            parent,
            delegation,
            attempt,
            selection.result_id.as_deref(),
        )?;
        if selection
            .result_id
            .as_ref()
            .is_some_and(|expected| expected != &id)
        {
            return Err(ApiError::conflict(
                "retained review result identity does not match",
            ));
        }
        let (_, provenance) = normalize_retained_review_attempt_delivery(&snapshot);
        let output = if provenance.raw_output_available {
            snapshot.raw_output.as_deref()
        } else {
            None
        }
        .ok_or_else(|| {
            ApiError::not_found(
                "raw output was unavailable at the retained terminal cut; no summary fallback",
            )
        })?;
        let page = delegation_result_output_page(output, offset, limit)?;
        let revision = self.inner.lock().expect("state mutex poisoned").revision;
        Ok(DelegationResultOutputResponse {
            review_attempt_state: Some(self.review_attempt_read_state(&snapshot, &id)),
            revision,
            delegation_id: delegation.to_owned(),
            child_session_id: snapshot.child_session_id,
            submission_attempt: Some(attempt),
            result_id: Some(id),
            output: page.output,
            offset_bytes: offset,
            next_offset_bytes: page.next_offset_bytes,
            total_bytes: output.len(),
            complete: page.next_offset_bytes.is_none(),
            summary_fallback: false,
            server_instance_id: self.server_instance_id.clone(),
        })
    }
}

fn retained_review_result_is_promoted_structured(snapshot: &ReviewAttemptSnapshot) -> bool {
    if snapshot.result.status == DelegationStatus::Canceled {
        return false;
    }
    if let Some(promoted) = snapshot.structured_result_promoted {
        return promoted;
    }
    if snapshot.provenance.submission != "validated" {
        return false;
    }
    let Some(body) = snapshot.original_submission_body.as_deref() else {
        return false;
    };
    let Ok(envelope) = serde_json::from_str::<DelegationReviewMailboxResult>(body) else {
        return false;
    };
    let expected = delegation_result_from_review_envelope(&envelope);
    expected.status == snapshot.result.status
        && expected.summary == snapshot.result.summary
        && expected.findings == snapshot.result.findings
        && expected.findings_incomplete == snapshot.result.findings_incomplete
}

/// Applies conservative delivery rules to retained unstructured Failed/Canceled
/// Reviewer attempts without mutating the stored snapshot identity.
fn normalize_retained_review_attempt_delivery(
    snapshot: &ReviewAttemptSnapshot,
) -> (DelegationResult, ReviewAttemptProvenance) {
    let mut result =
        delegation_result_for_policy(&snapshot.result, &snapshot.write_policy).into_owned();
    let mut provenance = snapshot.provenance.clone();
    let unstructured_non_completed = result.status == DelegationStatus::Canceled
        || (result.status == DelegationStatus::Failed
            && !retained_review_result_is_promoted_structured(snapshot));
    if unstructured_non_completed {
        let unstarted_followup_cancel = result.status == DelegationStatus::Canceled
            && result.summary == FOLLOWUP_CANCELED_BEFORE_START_SUMMARY;
        let confirmed_no_output = snapshot.confirmed_no_output == Some(true);
        let legacy_unconfirmed_cancel = result.status == DelegationStatus::Canceled
            && !confirmed_no_output
            && result.findings_incomplete.is_none()
            && !unstarted_followup_cancel;
        let legacy_unconfirmed_failed_followup = result.status == DelegationStatus::Failed
            && snapshot.submission_attempt > 1
            && snapshot.confirmed_no_output.is_none()
            && snapshot.structured_result_promoted.is_none()
            && snapshot.result.findings_incomplete != Some(true);
        if unstarted_followup_cancel
            && provenance.submission == "missing"
            && (confirmed_no_output || result.findings_incomplete != Some(true))
        {
            if result.findings_incomplete.is_none() {
                result.findings_incomplete = Some(false);
            }
            provenance.raw_output_available = false;
            result.original_output_unavailable = Some(true);
        } else {
            if !confirmed_no_output && result.findings_incomplete != Some(true) {
                result.findings_incomplete = Some(true);
            }
            if legacy_unconfirmed_cancel
                || unstarted_followup_cancel
                || legacy_unconfirmed_failed_followup
            {
                provenance.raw_output_available = false;
                result.original_output_unavailable = Some(true);
            } else if snapshot.raw_output.is_none() {
                provenance.raw_output_available = false;
                result.original_output_unavailable = Some(true);
            }
        }
    }
    if snapshot.original_output_unavailable == Some(true) {
        provenance.raw_output_available = false;
        result.original_output_unavailable = Some(true);
    }
    (result, provenance)
}
