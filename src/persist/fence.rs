/*
Content-specific persist acknowledgements.
Owns fence identity, completion and worker batching alongside state/app_boot.rs and
persist/mod.rs. This is a new boundary, not a moved implementation. It does not own
delegation admission, provider delivery, SQL schema, or HTTP response policy.
*/

use super::observer::{
    PersistAttempt, PersistOperation, PersistTickId, current_persist_tick, persist_observe_attempt,
};
use crate::acceptance::AcceptanceRetiredCheckReceipt;
use crate::declared_run::DeclaredRunReservation;
use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::named_root::EngramAuthorityImage;
use crate::engram::named_root::{
    EngramNamedRootReleaseAudit, engram_named_root_release_in_metadata,
};
use crate::engram::source::{EngramSourceSightingOwner, source_observation_removal_content};
use crate::federation::entrypoints::FederationBindingsFence;
use crate::federation::executor::FederationExecutorOperation;
use crate::gemini::GeminiConversationState;
use crate::persist::PersistTickTimings;
use crate::persist::federation_committed_image_matches;
use crate::persist::{
    PersistCheckpointMirrorLedgerMismatch, PersistFenceMetadataKey, PersistMetadataUnitCache,
    PersistTranscriptBaseline, PersistTranscriptPredecessorChanged, SqlitePersistConnectionCache,
    persist_delta_via_cache_timed, read_keyed_fence_metadata, read_metadata_for_fence,
    read_persisted_metadata_object_entry,
};
use crate::persist::{PersistedSessionRecord, PersistedState};
use crate::persist::{persist_observe_phase, persist_observed_us};
use crate::prompt_queue::PromptDeliveryDisposition;
use crate::prompt_queue::queued_prompt_durability_persisted_content;
use crate::remote_prompt::RemotePromptPrimaryAssociation;
use crate::state::app_boot::PersistWorkerWaitOutcome;
use crate::state::{PersistDelta, PersistRequest, SessionRecord};
#[cfg(test)]
use crate::test_run::TEST_HISTORY_COMMITTED;
use crate::test_run::{
    TestRunCommandObservation, TestRunCompacted, TestRunRegistration,
    typed_registration_pair_is_durable,
};
use crate::wire::{DelegationRecord, DelegationWaitRecord};
use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::{Arc, Condvar, Mutex, mpsc};

fn deferred_snapshot_if_autocommit(
    connection: &rusqlite::Connection,
) -> rusqlite::Result<Option<rusqlite::Transaction<'_>>> {
    if connection.is_autocommit() {
        Ok(Some(rusqlite::Transaction::new_unchecked(
            connection,
            rusqlite::TransactionBehavior::Deferred,
        )?))
    } else {
        Ok(None)
    }
}

/// A captured session-row mutation sequence. Its identity survives clones,
/// but a reload starts a different sequence even if counters repeat.
#[derive(Clone)]
pub(crate) struct PersistSessionWriteStamp {
    pub(crate) incarnation: Arc<()>,
    pub(crate) mutation_stamp: u64,
}

impl PersistSessionWriteStamp {
    pub(crate) fn capture(record: &SessionRecord) -> Self {
        Self {
            incarnation: record.persist_incarnation.clone(),
            mutation_stamp: record.mutation_stamp,
        }
    }

    pub(crate) fn covers(&self, earlier: &Self) -> bool {
        Arc::ptr_eq(&self.incarnation, &earlier.incarnation)
            && self.mutation_stamp >= earlier.mutation_stamp
    }
}

/// Equality is deliberately about materialized content, not the global
/// revision or the collector watermark (which can advance past deferred rows).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone)]
pub(crate) enum PersistFenceTarget {
    Federation(Value),
    FederationBindings(Box<FederationBindingsFence>),
    ProviderCapacityRecovery {
        session_id: String,
        content: Value,
    },
    /// Withdrawal requires both a session write and consumed producer markers.
    WaitWithdrawal(Box<crate::prompt_queue::wait_delivery::Withdrawal>),
    /// Exact ordinary queue/receipt content, read back from its owning row.
    OrdinarySessionRow {
        session_id: String,
        content: Value,
    },
    GeminiConversation {
        session_id: String,
        expected: GeminiConversationState,
    },
    /// Human intake/promotion needs a committed own row at or after its cut,
    /// so an unrelated queue edit cannot invalidate its acknowledgement.
    HumanPromptRow {
        session_id: String,
        minimum: PersistSessionWriteStamp,
    },
    EngramWorkAuthority(Box<EngramAuthorityImage>),
    /// An operator release of a retained named root: its audit record and
    /// the removal of its selection, both in the committed metadata
    /// (`engram/named_root/release.rs`).
    EngramNamedRootRelease(Box<EngramNamedRootReleaseAudit>),
    EngramObservation {
        session_id: String,
        content: Value,
    },
    EngramObservationRemoval {
        session_id: String,
        content: Value,
    },
    EngramSourceObservation {
        owner: Box<EngramSourceSightingOwner>,
        session_id: String,
        session_content: Value,
    },
    EngramSourceSightingHistory(Box<EngramSourceSightingOwner>),
    Delegation(Box<DelegationRecord>),
    WaitRegistration(DelegationWaitRecord),
    /// The test-run card epoch, which must be durable before any card is
    /// created (`test_run/cards.rs`).
    TestRunCardsEpoch(String),
    TestRunRegistration(TestRunRegistration),
    /// Verification replay custody requires the registration in committed SQLite.
    TestRunRegistrationReadback(TestRunRegistration),
    TypedTestRunRegistration(Box<TestRunRegistration>),
    RetiredCheckDisposition {
        run_id: String,
        receipt: AcceptanceRetiredCheckReceipt,
    },
    TestRunObservation(Box<TestRunCommandObservation>),
    // Later terminal fields may change while the immutable start is flushed.
    DeclaredRunReservation(Box<DeclaredRunReservation>),
    TestRunCompaction(Box<TestRunCompacted>),
    /// A held queued prompt: its hold's nonce and the exact entry, both read
    /// back from the durable session row (`queued_prompt_durability.rs`).
    #[cfg_attr(not(test), allow(dead_code))]
    QueuedPromptDurability {
        session_id: String,
        prompt_id: String,
        content: Value,
    },
    // One session-row transaction must contain both the immutable held entry
    // and its remote operation/attempt association before either can dispatch.
    FederationExecutorQueue {
        session_id: String,
        prompt_id: String,
        content: Value,
        operation: Box<FederationExecutorOperation>,
        write_ahead: String,
    },
    RemotePromptQueue {
        session_id: String,
        prompt_id: String,
        content: Value,
        association: Box<RemotePromptPrimaryAssociation>,
        write_ahead: String,
    },
    // The queue may already have been promoted, but its exact operation and
    // current handoff nonce must still be durable before journal repair/send.
    FederationExecutorHandoff {
        session_id: String,
        prompt_id: String,
        operation: Box<FederationExecutorOperation>,
        write_ahead: String,
    },
    /// A receipted prompt's write-ahead hand-off record, read back from the
    /// durable session row: handing off under exactly this write-ahead nonce
    /// (`prompt_delivery.rs`).
    PromptDeliveryWriteAhead {
        session_id: String,
        prompt_id: String,
        write_ahead: String,
    },
}

fn retired_check_disposition_in_metadata(
    metadata: &PersistedState,
    run_id: &str,
    receipt: &AcceptanceRetiredCheckReceipt,
) -> bool {
    let matches =
        |row: &TestRunRegistration| row.retired_check_disposition.as_ref() == Some(receipt);
    metadata
        .test_run_registrations
        .get(run_id)
        .is_some_and(matches)
        || metadata
            .test_run_compacted
            .get(run_id)
            .filter(|row| row.compacted)
            .and_then(|row| row.registration.as_ref())
            .is_some_and(matches)
}

impl PersistFenceTarget {
    pub(crate) fn is_in_delta(&self, delta: &PersistDelta) -> bool {
        match self {
            Self::Federation(_) | Self::FederationBindings(_) => false,
            Self::EngramWorkAuthority(image) => {
                ![
                    "engramWorkNamingHistory",
                    "engramWorkSourceRoots",
                    "engramNamedRootJournal",
                ]
                .iter()
                .any(|field| delta.metadata.metadata_collection_is_omitted(field))
                    && !delta
                        .metadata
                        .metadata_collection_is_patched("engramNamedRootJournal")
                    && image.matches_metadata(&delta.metadata)
            }
            Self::EngramNamedRootRelease(audit) => {
                !["engramNamedRootReleaseAudit", "engramWorkSourceRoots"]
                    .iter()
                    .any(|field| delta.metadata.metadata_collection_is_omitted(field))
                    && engram_named_root_release_in_metadata(audit, &delta.metadata)
            }
            // Session serialization may isolate an invalid row from a delta.
            // Only read-back on the writer connection proves this content.
            Self::WaitWithdrawal(_)
            | Self::OrdinarySessionRow { .. }
            | Self::GeminiConversation { .. }
            | Self::HumanPromptRow { .. }
            | Self::EngramObservation { .. }
            | Self::EngramObservationRemoval { .. }
            | Self::EngramSourceObservation { .. }
            | Self::EngramSourceSightingHistory(_)
            | Self::QueuedPromptDurability { .. }
            | Self::FederationExecutorQueue { .. }
            | Self::RemotePromptQueue { .. }
            | Self::FederationExecutorHandoff { .. }
            | Self::PromptDeliveryWriteAhead { .. }
            | Self::ProviderCapacityRecovery { .. } => false,
            Self::Delegation(expected) => delta
                .changed_delegations
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|actual| actual == expected.as_ref()),
            Self::WaitRegistration(expected) => delta
                .metadata
                .delegation_waits
                .iter()
                .any(|actual| &actual.source == expected),
            Self::TestRunCardsEpoch(expected) => {
                !delta
                    .metadata
                    .metadata_collection_is_omitted("testRunCardsEpoch")
                    && delta.metadata.test_run_cards_epoch.as_deref() == Some(expected.as_str())
            }
            Self::TestRunRegistration(expected) => delta
                .metadata
                .test_run_registrations
                .get(&expected.run_id)
                .is_some_and(|actual| actual.matches_registration_snapshot(expected)),
            Self::TestRunRegistrationReadback(_) | Self::TypedTestRunRegistration(_) => false,
            Self::RetiredCheckDisposition { run_id, receipt } => {
                retired_check_disposition_in_metadata(&delta.metadata, run_id, receipt)
            }
            Self::TestRunObservation(expected) => {
                delta
                    .metadata
                    .test_run_observations
                    .get(&expected.execution_id)
                    == Some(expected.as_ref())
            }
            Self::DeclaredRunReservation(expected) => delta
                .metadata
                .test_run_observations
                .get(&expected.execution_id)
                .is_some_and(|row| row.declared_native.as_ref() == Some(expected.as_ref())),
            Self::TestRunCompaction(expected) => {
                delta
                    .metadata
                    .test_run_compacted
                    .get(&expected.summary.run_id)
                    == Some(expected.as_ref())
            }
        }
    }

    /// True when `delta` proves this fence can never be acknowledged: the
    /// work's owner moved to a later version than the image's, and owner
    /// versions only grow. Only an authority image is superseded this way;
    /// every other target keeps waiting as before.
    fn is_superseded_by(
        &self,
        delta: &PersistDelta,
        connection: Option<&rusqlite::Connection>,
        metadata_cache: Option<&PersistMetadataUnitCache>,
    ) -> Result<bool> {
        let Self::EngramWorkAuthority(image) = self else {
            return Ok(false);
        };
        let naming_omitted = delta
            .metadata
            .metadata_collection_is_omitted("engramWorkNamingHistory");
        if !naming_omitted && image.is_superseded_by_metadata(&delta.metadata) {
            return Ok(true);
        }
        if naming_omitted
            || delta
                .metadata
                .metadata_collection_is_patched("engramWorkNamingHistory")
        {
            let Some(connection) = connection else {
                return Ok(false);
            };
            let _snapshot = deferred_snapshot_if_autocommit(connection)?;
            return Ok(read_keyed_fence_metadata(
                connection,
                metadata_cache,
                &["engramWorkNamingHistory"],
                PersistFenceMetadataKey::Work(&image.store, &image.work_id),
            )?
            .is_some_and(|metadata| image.is_superseded_by_metadata(&metadata)));
        }
        Ok(false)
    }

    /// A request can arrive after the worker drained its channel but before
    /// that tick committed this content. Its next delta then omits the stable
    /// row. Verify the stored bytes on the SAME cached writer connection; do
    /// not open another connection or treat row existence as proof. The one
    /// exception is a test state's manual write refused as stale, whose cached
    /// connection is already invalidated (`engram_authority_manual_write`).
    pub(crate) fn is_already_durable(&self, connection: &rusqlite::Connection) -> Result<bool> {
        self.is_already_durable_with_metadata(connection, None)
    }

    pub(crate) fn is_already_durable_with_metadata(
        &self,
        connection: &rusqlite::Connection,
        metadata_cache: Option<&PersistMetadataUnitCache>,
    ) -> Result<bool> {
        let _snapshot = deferred_snapshot_if_autocommit(connection)?;
        match self {
            // Runtime-only writer proof; stored bytes or a delta watermark
            // cannot certify the captured incarnation and own-row write.
            Self::HumanPromptRow { .. } | Self::WaitWithdrawal(_) => Ok(false),
            Self::Federation(expected) => federation_committed_image_matches(connection, expected),
            Self::FederationBindings(expected) => expected.is_already_durable(connection),
            Self::GeminiConversation {
                session_id,
                expected,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(actual.session.id == *session_id
                    && actual.external_session_id.as_deref() == Some(expected.external_id.as_str())
                    && actual.gemini_conversation.as_ref() == Some(expected))
            }
            Self::OrdinarySessionRow {
                session_id,
                content,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(actual.session.id == *session_id
                    && ordinary_session_row_persisted_content(&actual) == *content)
            }
            Self::EngramObservationRemoval {
                session_id,
                content,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(actual.session.id == *session_id
                    && source_observation_removal_content(&actual) == *content)
            }
            Self::EngramSourceSightingHistory(owner) => {
                let Some(metadata) = read_keyed_fence_metadata(
                    connection,
                    metadata_cache,
                    &["engramSourceSightings"],
                    PersistFenceMetadataKey::Sighting(&owner.0),
                )?
                else {
                    return Ok(false);
                };
                Ok(owner.matches_metadata(&metadata))
            }
            Self::EngramSourceObservation {
                owner,
                session_id,
                session_content,
            } => {
                let Some(metadata) = read_keyed_fence_metadata(
                    connection,
                    metadata_cache,
                    &["engramSourceSightings"],
                    PersistFenceMetadataKey::Sighting(&owner.0),
                )?
                else {
                    return Ok(false);
                };
                if !owner.matches_metadata(&metadata) {
                    return Ok(false);
                }
                // Metadata and the observation row must both have committed on
                // this same writer connection; a quarantined row cannot ACK.
                Self::EngramObservation {
                    session_id: session_id.clone(),
                    content: session_content.clone(),
                }
                .is_already_durable(connection)
            }
            Self::EngramNamedRootRelease(audit) => {
                let Some(metadata) = read_keyed_fence_metadata(
                    connection,
                    metadata_cache,
                    &["engramNamedRootReleaseAudit", "engramWorkSourceRoots"],
                    PersistFenceMetadataKey::Release(audit),
                )?
                else {
                    return Ok(false);
                };
                Ok(engram_named_root_release_in_metadata(audit, &metadata))
            }
            Self::EngramWorkAuthority(image) => {
                let Some(metadata) = read_keyed_fence_metadata(
                    connection,
                    metadata_cache,
                    &[
                        "engramWorkNamingHistory",
                        "engramWorkSourceRoots",
                        "engramNamedRootJournal",
                        "engramSourceRootGeneration",
                    ],
                    PersistFenceMetadataKey::Work(&image.store, &image.work_id),
                )?
                else {
                    return Ok(false);
                };
                Ok(image.matches_metadata(&metadata))
            }
            Self::ProviderCapacityRecovery {
                session_id,
                content,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(serde_json::to_value(&actual.provider_capacity_retry)? == *content)
            }
            Self::EngramObservation {
                session_id,
                content,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(actual.session.id == *session_id
                    && engram_observation_persisted_content(&actual) == *content)
            }
            Self::Delegation(expected) => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM delegations WHERE id = ?1",
                        [&expected.id],
                        |row| row.get(0),
                    )
                    .optional()
                    .context("failed to verify persisted delegation fence")?;
                let expected_json = serde_json::to_string(expected.as_ref())
                    .context("failed to serialize delegation fence target")?;
                Ok(stored.as_deref() == Some(expected_json.as_str()))
            }
            Self::WaitRegistration(expected) => Ok(read_metadata_for_fence(
                connection,
                &["delegationWaits"],
            )?
            .is_some_and(|metadata| {
                metadata
                    .delegation_waits
                    .iter()
                    .any(|actual| &actual.source == expected)
            })),
            Self::TestRunCardsEpoch(expected) => Ok(read_metadata_for_fence(
                connection,
                &["testRunCardsEpoch"],
            )?
            .is_some_and(|metadata| {
                metadata.test_run_cards_epoch.as_deref() == Some(expected.as_str())
            })),
            Self::TypedTestRunRegistration(expected) => {
                typed_registration_pair_is_durable(connection, expected)
            }
            Self::TestRunRegistration(expected) | Self::TestRunRegistrationReadback(expected) => {
                Ok(read_persisted_metadata_object_entry::<TestRunRegistration>(
                    connection,
                    "testRunRegistrations",
                    &expected.run_id,
                )?
                .flatten()
                .is_some_and(|actual| {
                    actual.run_id == expected.run_id
                        && actual.matches_registration_snapshot(expected)
                }))
            }
            Self::RetiredCheckDisposition { run_id, receipt } => {
                let matches = |row: &TestRunRegistration| {
                    row.run_id == *run_id && row.retired_check_disposition.as_ref() == Some(receipt)
                };
                if read_persisted_metadata_object_entry::<TestRunRegistration>(
                    connection,
                    "testRunRegistrations",
                    run_id,
                )?
                .flatten()
                .is_some_and(|row| matches(&row))
                {
                    return Ok(true);
                }
                Ok(read_persisted_metadata_object_entry::<TestRunCompacted>(
                    connection,
                    "testRunCompacted",
                    run_id,
                )?
                .flatten()
                .filter(|row| row.compacted && row.summary.run_id == *run_id)
                .and_then(|row| row.registration)
                .is_some_and(|row| matches(&row)))
            }
            Self::TestRunObservation(expected) => Ok(read_persisted_metadata_object_entry::<
                TestRunCommandObservation,
            >(
                connection,
                "testRunObservations",
                &expected.execution_id,
            )?
            .flatten()
            .is_some_and(|actual| {
                actual.execution_id == expected.execution_id && actual == *expected.as_ref()
            })),
            Self::DeclaredRunReservation(expected) => Ok(read_persisted_metadata_object_entry::<
                TestRunCommandObservation,
            >(
                connection,
                "testRunObservations",
                &expected.execution_id,
            )?
            .flatten()
            .is_some_and(|row| {
                row.execution_id == expected.execution_id
                    && row.declared_native.as_ref() == Some(expected.as_ref())
            })),
            Self::TestRunCompaction(expected) => {
                Ok(read_persisted_metadata_object_entry::<TestRunCompacted>(
                    connection,
                    "testRunCompacted",
                    &expected.summary.run_id,
                )?
                .flatten()
                .is_some_and(|actual| {
                    actual.summary.run_id == expected.summary.run_id && actual == *expected.as_ref()
                }))
            }
            // The hold's nonce and the exact queued entry must both be in the
            // committed row; a removed or replaced entry never matches.
            Self::QueuedPromptDurability {
                session_id,
                prompt_id,
                content,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(
                    queued_prompt_durability_persisted_content(&actual, prompt_id).as_ref()
                        == Some(content),
                )
            }
            Self::RemotePromptQueue {
                session_id,
                prompt_id,
                content,
                association,
                write_ahead,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id=?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(association.prompt_id() == *prompt_id
                    && queued_prompt_durability_persisted_content(&actual, prompt_id).as_ref()
                        == Some(content)
                    && actual
                        .prompt_deliveries
                        .get(prompt_id)
                        .is_some_and(|delivery| {
                            delivery.remote_prompt.as_ref() == Some(association.as_ref())
                                && delivery.federation_operation.is_none()
                                && delivery.write_ahead == *write_ahead
                        }))
            }
            Self::FederationExecutorQueue {
                session_id,
                prompt_id,
                content,
                operation,
                write_ahead,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(
                    queued_prompt_durability_persisted_content(&actual, prompt_id).as_ref()
                        == Some(content)
                        && actual
                            .prompt_deliveries
                            .get(prompt_id)
                            .is_some_and(|delivery| {
                                delivery.federation_operation.as_ref() == Some(operation.as_ref())
                                    && delivery.write_ahead == *write_ahead
                            }),
                )
            }
            Self::FederationExecutorHandoff {
                session_id,
                prompt_id,
                operation,
                write_ahead,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(actual
                    .prompt_deliveries
                    .get(prompt_id)
                    .is_some_and(|delivery| {
                        delivery.federation_operation.as_ref() == Some(operation.as_ref())
                            && delivery.write_ahead == *write_ahead
                            && delivery.disposition == PromptDeliveryDisposition::HandingOff
                    }))
            }
            // The committed row must hold this exact hand-off record; a
            // return to pending writes a fresh nonce that never matches.
            Self::PromptDeliveryWriteAhead {
                session_id,
                prompt_id,
                write_ahead,
            } => {
                let stored: Option<String> = connection
                    .query_row(
                        "SELECT value_json FROM sessions WHERE id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(stored) = stored else {
                    return Ok(false);
                };
                let actual: PersistedSessionRecord = serde_json::from_str(&stored)?;
                Ok(actual
                    .prompt_deliveries
                    .get(prompt_id)
                    .is_some_and(|delivery| {
                        delivery.disposition == PromptDeliveryDisposition::HandingOff
                            && delivery.write_ahead == *write_ahead
                    }))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PersistFenceError {
    /// Acceptance is uncertain if the deadline raced an in-flight commit.
    Deadline,
    WriteFailed(String),
    Shutdown,
    WorkerStopped,
    /// The content was replaced by a later owner, so no write can match it.
    Superseded,
}

pub(crate) type PersistFenceResult = std::result::Result<(), PersistFenceError>;

/// How far the writer took a fence, so a caller whose deadline passes can
/// say where the time went. It moves forward with the writer and back to
/// `InTick` when a later tick takes the fence again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersistFencePhase {
    /// Sent, but still in the writer's channel behind whatever it is doing.
    Queued,
    /// Taken by the writer; its next tick has not started.
    Accepted,
    /// Inside a tick, from collection through fence acknowledgement.
    InTick,
    /// A tick committed without this fence's content.
    WrittenUnmatched,
}

impl PersistFencePhase {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued for the writer",
            Self::Accepted => "accepted, awaiting a writer tick",
            Self::InTick => "in a writer tick",
            Self::WrittenUnmatched => "written but unmatched",
        }
    }
}

/// What the writer last did with a fence. Diagnostic only: it never
/// resolves a fence or decides what a caller may do.
#[derive(Clone, Debug)]
pub(crate) struct PersistFenceProgress {
    pub(crate) phase: PersistFencePhase,
    /// When the tick now holding the fence started, on the real clock.
    tick_started: Option<std::time::Instant>,
    tick_id: Option<PersistTickId>,
    /// Phase timings of the last tick that finished with the fence.
    pub(crate) last_tick: Option<(Option<PersistTickId>, PersistTickTimings)>,
}

impl PersistFenceProgress {
    /// The phase and what the writer's time went to, for a deadline report.
    /// The tick's age is real time, as the writer runs on it, even where the
    /// fence's own deadline runs on a scripted budget clock.
    pub(crate) fn describe(&self) -> String {
        self.describe_at(std::time::Instant::now(), true)
    }

    /// A registration can still fail after acknowledgement. Use the time
    /// of the fence observation even when rendering at the end of the request.
    pub(crate) fn describe_at(
        &self,
        observed_at: std::time::Instant,
        include_identity: bool,
    ) -> String {
        let mut text = self.phase.label().to_owned();
        if let (PersistFencePhase::InTick, Some(started)) = (self.phase, self.tick_started) {
            let age = observed_at.saturating_duration_since(started);
            text.push_str(&format!(" for {} ms", age.as_millis()));
        }
        if include_identity && let Some(id) = self.tick_id {
            text.push_str(&format!(" ({id})"));
        }
        if let Some((id, last)) = &self.last_tick {
            text.push_str(&format!(
                "; last tick {} ms: {}",
                last.total().as_millis(),
                last.summary()
            ));
            if include_identity && let Some(id) = id {
                text.push_str(&format!(" ({id})"));
            }
        }
        text
    }
}

pub(crate) struct PersistFenceCompletion {
    pub(crate) result: Mutex<Option<PersistFenceResult>>,
    pub(crate) changed: Condvar,
    pub(crate) deadline: std::time::Instant,
    pub(crate) clock: EngramBudgetClock,
    pub(crate) progress: Mutex<PersistFenceProgress>,
}

impl PersistFenceCompletion {
    pub(crate) fn progress(&self) -> std::sync::MutexGuard<'_, PersistFenceProgress> {
        self.progress
            .lock()
            .expect("persist fence progress mutex poisoned")
    }

    /// True only when this call recorded a successful acknowledgement.
    fn resolve_at(&self, result: PersistFenceResult, now: std::time::Instant) -> bool {
        let mut slot = self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            let resolved = if now >= self.deadline {
                Err(PersistFenceError::Deadline)
            } else {
                result
            };
            let acknowledged = resolved.is_ok();
            *slot = Some(resolved);
            self.changed.notify_all();
            return acknowledged;
        }
        false
    }

    pub(crate) fn poll_at(&self, now: std::time::Instant) -> Option<PersistFenceResult> {
        let mut slot = self
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() && now >= self.deadline {
            *slot = Some(Err(PersistFenceError::Deadline));
            self.changed.notify_all();
        }
        slot.clone()
    }
}

/// Runs once, on the thread that records this fence's successful ACK, after
/// the completion mutex is released. Never on a failure, Deadline or Drop.
pub(crate) type PersistFenceAcknowledgement = Box<dyn FnOnce() + Send>;

/// Runs once, on the thread that resolves the fence, with its final result:
/// an acknowledgement, a failure, Deadline, or WorkerStopped on drop.
pub(crate) type PersistFenceResolution = Box<dyn FnOnce(PersistFenceResult) + Send>;

pub(crate) struct PersistFence {
    pub(crate) target: PersistFenceTarget,
    pub(crate) observed_created_at: std::time::Instant,
    pub(crate) completion: Arc<PersistFenceCompletion>,
    pub(crate) on_acknowledged: Mutex<Option<PersistFenceAcknowledgement>>,
    pub(crate) on_resolved: Mutex<Option<PersistFenceResolution>>,
    /// The fence acknowledges a retry record, which the retry tick polls,
    /// rather than an admission's own durability, which its dispatch waits
    /// on. The writer treats both alike; a test writer tells them apart by
    /// this, not by the clock both are measured on.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) retry_acknowledgement: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct PersistFenceWaiter {
    pub(crate) completion: Arc<PersistFenceCompletion>,
}

impl PersistFence {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(
        target: PersistFenceTarget,
        deadline: std::time::Instant,
    ) -> (Self, PersistFenceWaiter) {
        Self::new_with_clock(target, deadline, EngramBudgetClock::Real)
    }

    pub(crate) fn new_with_clock(
        target: PersistFenceTarget,
        deadline: std::time::Instant,
        clock: EngramBudgetClock,
    ) -> (Self, PersistFenceWaiter) {
        let completion = Arc::new(PersistFenceCompletion {
            result: Mutex::new(None),
            changed: Condvar::new(),
            deadline,
            clock,
            progress: Mutex::new(PersistFenceProgress {
                phase: PersistFencePhase::Queued,
                tick_started: None,
                tick_id: None,
                last_tick: None,
            }),
        });
        (
            Self {
                target,
                observed_created_at: std::time::Instant::now(),
                completion: completion.clone(),
                on_acknowledged: Mutex::new(None),
                on_resolved: Mutex::new(None),
                retry_acknowledgement: false,
            },
            PersistFenceWaiter { completion },
        )
    }

    /// Marks the fence as a retry record's acknowledgement
    /// (`retry_acknowledgement`).
    pub(crate) fn retry_acknowledgement(mut self) -> Self {
        self.retry_acknowledgement = true;
        self
    }

    /// A completion hook for a caller that does not wait. It adds no timer or
    /// retry: the fence still resolves only by the writer, its deadline or
    /// its drop, and the hook runs only for the writer's exact ACK.
    #[cfg(test)]
    pub(crate) fn on_acknowledged(self, hook: impl FnOnce() + Send + 'static) -> Self {
        if let Ok(mut slot) = self.on_acknowledged.lock() {
            *slot = Some(Box::new(hook));
        }
        self
    }

    /// A completion hook for a caller that must also learn of a failure. Like
    /// `on_acknowledged` it adds no timer or retry, and it runs at most once,
    /// with the result the fence resolved to.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn on_resolved(
        self,
        hook: impl FnOnce(PersistFenceResult) + Send + 'static,
    ) -> Self {
        if let Ok(mut slot) = self.on_resolved.lock() {
            *slot = Some(Box::new(hook));
        }
        self
    }

    pub(crate) fn finish(&self, result: PersistFenceResult) {
        let acknowledged = self
            .completion
            .resolve_at(result, self.completion.clock.now());
        self.completion.clock.notify();
        if acknowledged {
            let hook = self
                .on_acknowledged
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(hook) = hook {
                hook();
            }
        }
        let resolution = self
            .on_resolved
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(hook) = resolution {
            // The fence's settled result, never the argument of a later call:
            // a terminal result does not change.
            let settled = self
                .completion
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(settled) = settled {
                hook(settled);
            }
        }
    }

    fn finish_acknowledgement(
        &self,
        result: PersistFenceResult,
        readback_error: Option<&anyhow::Error>,
    ) {
        self.finish(result);
        self.observe_acknowledgement(readback_error);
    }

    fn observe_acknowledgement(&self, readback_error: Option<&anyhow::Error>) {
        let attempt = match self
            .completion
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            Some(Ok(())) => PersistAttempt::Succeeded,
            Some(Err(PersistFenceError::Deadline)) => PersistAttempt::Deadline,
            Some(Err(PersistFenceError::Superseded)) => PersistAttempt::Superseded,
            Some(Err(PersistFenceError::WriteFailed(_))) => {
                readback_error.map_or(PersistAttempt::Failed(None), PersistAttempt::from_error)
            }
            Some(Err(PersistFenceError::Shutdown | PersistFenceError::WorkerStopped)) => {
                PersistAttempt::Failed(None)
            }
            None => PersistAttempt::Pending,
        };
        persist_observe_attempt(PersistOperation::Acknowledge, attempt);
    }
}

impl Drop for PersistFence {
    fn drop(&mut self) {
        // Covers a disconnected request channel, worker unwind, and a batch
        // abandoned before writing. An already terminal result never changes.
        self.finish(Err(PersistFenceError::WorkerStopped));
    }
}

#[cfg_attr(not(test), allow(dead_code))]
impl PersistFenceWaiter {
    /// Now, on the clock this fence's deadline is measured on: a caller that
    /// polls the fence reads it there, never on another clock.
    pub(crate) fn now(&self) -> std::time::Instant {
        self.completion.clock.now()
    }

    /// Blocking boundary: the caller must release StateInner before entering.
    pub(crate) fn wait(self) -> PersistFenceResult {
        #[cfg(test)]
        if matches!(self.completion.clock, EngramBudgetClock::Scripted(_)) {
            return self
                .completion
                .clock
                .wait_scripted(self.completion.deadline, |now| self.completion.poll_at(now))
                .unwrap_or(Err(PersistFenceError::Deadline));
        }
        let mut slot = self
            .completion
            .result
            .lock()
            .expect("persist fence mutex poisoned");
        loop {
            if let Some(result) = slot.as_ref() {
                return result.clone();
            }
            let remaining = self
                .completion
                .deadline
                .saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                *slot = Some(Err(PersistFenceError::Deadline));
                self.completion.changed.notify_all();
                return Err(PersistFenceError::Deadline);
            }
            (slot, _) = self
                .completion
                .changed
                .wait_timeout(slot, remaining)
                .expect("persist fence mutex poisoned");
        }
    }

    /// Like `wait`, but no later than `until`: `None` means still unresolved
    /// at that moment. The fence stays live up to its own deadline, so the
    /// caller may look at its state and wait again. Same blocking boundary.
    pub(crate) fn wait_until(&self, until: std::time::Instant) -> Option<PersistFenceResult> {
        #[cfg(test)]
        if matches!(self.completion.clock, EngramBudgetClock::Scripted(_)) {
            return self
                .completion
                .clock
                .wait_scripted(until.min(self.completion.deadline), |now| {
                    self.completion.poll_at(now)
                });
        }
        let mut slot = self
            .completion
            .result
            .lock()
            .expect("persist fence mutex poisoned");
        loop {
            if let Some(result) = slot.as_ref() {
                return Some(result.clone());
            }
            let now = std::time::Instant::now();
            if now >= self.completion.deadline {
                *slot = Some(Err(PersistFenceError::Deadline));
                self.completion.changed.notify_all();
                return Some(Err(PersistFenceError::Deadline));
            }
            let limit = until.min(self.completion.deadline);
            if now >= limit {
                return None;
            }
            (slot, _) = self
                .completion
                .changed
                .wait_timeout(slot, limit - now)
                .expect("persist fence mutex poisoned");
        }
    }

    /// What the writer last did with this fence, for a deadline report.
    pub(crate) fn progress(&self) -> PersistFenceProgress {
        self.completion.progress().clone()
    }

    /// The content this fence names was superseded, so nobody waits for it
    /// any more: resolve it, and the worker stops retrying on its behalf.
    pub(crate) fn abandon(self) {
        self.completion.resolve_at(
            Err(PersistFenceError::Deadline),
            self.completion.clock.now(),
        );
        self.completion.clock.notify();
    }
}

#[derive(Default)]
pub(crate) struct PersistFenceBatch {
    pub(crate) pending: Vec<PersistFence>,
    observed_accepted: usize,
    observed_age_max_us: u64,
}

impl PersistFenceBatch {
    pub(crate) fn accept(&mut self, request: PersistRequest) -> PersistWorkerWaitOutcome {
        match request {
            PersistRequest::Delta => PersistWorkerWaitOutcome::Process,
            PersistRequest::Shutdown => PersistWorkerWaitOutcome::Shutdown,
            PersistRequest::Fence(fence) => {
                self.observed_accepted = self.observed_accepted.saturating_add(1);
                self.observed_age_max_us = self.observed_age_max_us.max(persist_observed_us(
                    std::time::Instant::now().saturating_duration_since(fence.observed_created_at),
                ));
                fence.completion.progress().phase = PersistFencePhase::Accepted;
                self.pending.push(*fence);
                PersistWorkerWaitOutcome::Process
            }
        }
    }

    /// A tick starts: every pending fence now waits on it. Marking again
    /// within the same tick keeps the first start, so collection counts.
    pub(crate) fn mark_in_tick(&self) {
        let started = std::time::Instant::now();
        let tick_id = current_persist_tick();
        for fence in &self.pending {
            let mut progress = fence.completion.progress();
            if progress.phase != PersistFencePhase::InTick || progress.tick_id != tick_id {
                progress.phase = PersistFencePhase::InTick;
                progress.tick_started = Some(started);
                progress.tick_id = tick_id;
            }
        }
    }

    /// Until all proofs finish, a deadline still sees the current tick.
    /// Publish the next phase and the completed attempt in one snapshot.
    /// Only retryable failures leave fences pending after a failed write.
    fn record_tick(&self, result: &Result<Vec<String>>, timings: Option<&PersistTickTimings>) {
        let phase = if result.is_ok() {
            PersistFencePhase::WrittenUnmatched
        } else {
            PersistFencePhase::Accepted
        };
        for fence in &self.pending {
            let mut progress = fence.completion.progress();
            progress.phase = phase;
            progress.tick_started = None;
            let id = progress.tick_id.take();
            progress.last_tick = timings.map(|timings| (id, timings.clone()));
        }
    }

    #[cfg(test)]
    pub(crate) fn drain(&mut self, rx: &mpsc::Receiver<PersistRequest>, shutdown: bool) -> bool {
        self.drain_observed(rx, shutdown).0
    }

    pub(crate) fn drain_observed(
        &mut self,
        rx: &mpsc::Receiver<PersistRequest>,
        mut shutdown: bool,
    ) -> (bool, usize) {
        let mut drained = 0;
        while let Ok(request) = rx.try_recv() {
            drained += 1;
            shutdown |= matches!(self.accept(request), PersistWorkerWaitOutcome::Shutdown);
        }
        (shutdown, drained)
    }

    pub(crate) fn take_observer_acceptance(&mut self) -> (usize, u64) {
        (
            std::mem::take(&mut self.observed_accepted),
            std::mem::take(&mut self.observed_age_max_us),
        )
    }

    pub(crate) fn fail(&mut self, error: PersistFenceError) {
        for fence in self.pending.drain(..) {
            fence.finish(Err(error.clone()));
        }
    }

    pub(crate) fn expire_resolved(&mut self) {
        self.pending.retain(|fence| {
            fence
                .completion
                .poll_at(fence.completion.clock.now())
                .is_none()
        });
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn finish_write(
        &mut self,
        delta: &PersistDelta,
        result: &Result<Vec<String>>,
        connection: Option<&rusqlite::Connection>,
    ) {
        self.finish_write_with_rows(delta, result, connection, None, None);
        self.record_tick(result, None);
    }

    fn finish_write_with_rows(
        &mut self,
        delta: &PersistDelta,
        result: &Result<Vec<String>>,
        connection: Option<&rusqlite::Connection>,
        committed_rows: Option<&HashMap<String, PersistTranscriptBaseline>>,
        metadata_cache: Option<&PersistMetadataUnitCache>,
    ) {
        if let Err(error) = result {
            if error.is::<PersistTranscriptPredecessorChanged>()
                || error.is::<PersistCheckpointMirrorLedgerMismatch>()
            {
                // The worker retries this delta with an invalidated baseline,
                // or collects a coherent cut from the same watermark. Retain
                // the original completions and deadlines for that tick; no
                // failed transaction can acknowledge their content.
                return;
            }
            self.fail(PersistFenceError::WriteFailed(format!("{error:#}")));
            return;
        }
        self.pending.retain(|fence| {
            if fence
                .completion
                .poll_at(fence.completion.clock.now())
                .is_some()
            {
                return false;
            }
            let proof = if let PersistFenceTarget::WaitWithdrawal(target) = &fence.target {
                // The session stamp covers the pause, queue and terminal receipts.
                // The two producer collections can commit apart from that row.
                let saved = committed_rows
                    .and_then(|rows| rows.get(&target.session_id))
                    .and_then(|row| row.row_stamp.as_ref())
                    .is_some_and(|written| written.covers(&target.minimum));
                if let (true, Some(connection)) = (saved, connection) {
                    read_metadata_for_fence(connection, &["delegationWaits", "testRunWaits"])
                        .map(|metadata| metadata.is_some_and(|m| target.consumed(&m)))
                } else {
                    Ok(false)
                }
            } else if let PersistFenceTarget::HumanPromptRow {
                session_id,
                minimum,
            } = &fence.target
            {
                Ok(committed_rows
                    .and_then(|rows| rows.get(session_id))
                    .and_then(|row| row.row_stamp.as_ref())
                    .is_some_and(|written| written.covers(minimum)))
            } else if fence.target.is_in_delta(delta) {
                Ok(true)
            } else if let Some(connection) = connection {
                // A partial delta cannot establish the readback's snapshot.
                // Read the entire target proof from one committed cut.
                fence
                    .target
                    .is_already_durable_with_metadata(connection, metadata_cache)
            } else {
                Ok(false)
            };
            match proof {
                Ok(true) => fence.finish_acknowledgement(Ok(()), None),
                // The delta was collected after this fence was accepted, so a
                // later owner in it means no future write can match.
                Ok(false) => match fence
                    .target
                    .is_superseded_by(delta, connection, metadata_cache)
                {
                    Ok(true) => {
                        fence.finish_acknowledgement(Err(PersistFenceError::Superseded), None)
                    }
                    Ok(false) => {
                        fence.observe_acknowledgement(None);
                        return true;
                    }
                    Err(error) => fence.finish_acknowledgement(
                        Err(PersistFenceError::WriteFailed(format!("{error:#}"))),
                        Some(&error),
                    ),
                },
                Err(error) => {
                    // The write itself committed; a read-back error fails this
                    // fence, not the worker's successful mutation watermark.
                    fence.finish_acknowledgement(
                        Err(PersistFenceError::WriteFailed(format!("{error:#}"))),
                        Some(&error),
                    );
                }
            }
            false
        });
    }
}

/// Test-only: the production writer calls `persist_delta_with_fences_timed`.
#[cfg(test)]
pub(crate) fn persist_delta_with_fences(
    cache: &mut SqlitePersistConnectionCache,
    path: &FsPath,
    delta: &PersistDelta,
    fences: &mut PersistFenceBatch,
) -> Result<Vec<String>> {
    persist_delta_with_fences_timed(
        cache,
        path,
        delta,
        fences,
        &mut PersistTickTimings::default(),
    )
}

/// `persist_delta_with_fences`, recording each write phase into `timings`
/// (whose `collect` the caller measured) and leaving them on the fences
/// that are still pending afterwards.
pub(crate) fn persist_delta_with_fences_timed(
    cache: &mut SqlitePersistConnectionCache,
    path: &FsPath,
    delta: &PersistDelta,
    fences: &mut PersistFenceBatch,
    timings: &mut PersistTickTimings,
) -> Result<Vec<String>> {
    fences.expire_resolved();
    fences.mark_in_tick();
    let result = persist_delta_via_cache_timed(cache, path, delta, timings);
    #[cfg(test)]
    if result.is_ok() {
        TEST_HISTORY_COMMITTED.with(|slot| {
            if let Some(committed) = slot.borrow_mut().as_mut() {
                committed(delta);
            }
        });
    }
    // persist_delta_via_cache returns only after COMMIT and the existing
    // post-commit integrity checks. No StateInner guard is held here.
    persist_observe_phase("acknowledge");
    let acknowledge_started = std::time::Instant::now();
    fences.finish_write_with_rows(
        delta,
        &result,
        cache.connection.as_ref(),
        Some(&cache.transcripts),
        cache.metadata_units.as_ref(),
    );
    timings.acknowledge = acknowledge_started.elapsed();
    fences.record_tick(&result, Some(timings));
    result
}

#[cfg(test)]
pub(crate) fn persist_delta_with_fences_using(
    delta: &PersistDelta,
    fences: &mut PersistFenceBatch,
    write: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    let result = write();
    fences.finish_write(delta, &result, None);
    result
}

// Shared capture/readback selectors. Neither a revision nor row existence is a
// receipt: the writer must contain the exact content selected by the owner.
pub(crate) fn ordinary_session_row_persisted_content(record: &PersistedSessionRecord) -> Value {
    json!({
        "queue": record.queued_prompts,
        "deliveries": record.prompt_deliveries,
        "holds": record.queued_prompt_durability_holds,
        "choices": record.human_queue_choices,
    })
}

pub(crate) fn engram_observation_persisted_content(record: &PersistedSessionRecord) -> Value {
    json!({
        "runtimeCheckpoint": record.engram_runtime_checkpoint,
        "activeTurn": record.engram_unadmitted_active_turn,
        "closingJobs": record.engram_unadmitted_closing_jobs,
        "reports": record.engram_unadmitted_reports,
    })
}

#[cfg(test)]
mod observer_tests {
    use super::{
        EngramBudgetClock, PersistCheckpointMirrorLedgerMismatch, PersistFence, PersistFenceBatch,
        PersistFenceError, PersistFencePhase, PersistFenceTarget, PersistRequest,
        PersistTranscriptPredecessorChanged, current_persist_tick,
    };
    use crate::persist::observer::{PersistObservedMetric, PersistObserver};
    use crate::persist::{PERSIST_SLOW_TICK_LOG_THRESHOLD, PersistTickTimings};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn fence_and_slow_log_identify_the_writer_and_each_pickup() {
        let clock = EngramBudgetClock::scripted();
        let now = clock.now();
        let pending = || {
            let (fence, waiter) = PersistFence::new_with_clock(
                PersistFenceTarget::TestRunCardsEpoch("private-epoch".into()),
                now + Duration::from_secs(1),
                clock.clone(),
            );
            let mut batch = PersistFenceBatch::default();
            batch.accept(PersistRequest::Fence(Box::new(fence)));
            (batch, waiter)
        };
        let (mut batch, waiter) = pending();
        let state = crate::tests::test_app_state();
        let delta = crate::state::collect_persist_delta_from_shared_state(&state.inner, 0);
        let (other_batch, other_waiter) = pending();
        let writer = Arc::new(PersistObserver::default());
        let other = Arc::new(PersistObserver::default());
        let wall = chrono::DateTime::UNIX_EPOCH;
        let slow = PersistTickTimings {
            statements: PERSIST_SLOW_TICK_LOG_THRESHOLD,
            ..Default::default()
        };
        assert!(!waiter.progress().describe().contains("writer_instance="));
        let mut scope = writer.begin_at_wall(now, wall);
        batch.mark_in_tick();
        let first = current_persist_tick().unwrap().to_string();
        assert!(first.starts_with("writer_instance=") && first.ends_with(" tick_number=1"));
        assert!(waiter.progress().describe().contains(&first));
        {
            let mut other_scope = other.begin_at_wall(now, wall);
            other_batch.mark_in_tick();
            let second_writer = current_persist_tick().unwrap().to_string();
            assert!(second_writer.ends_with(" tick_number=1"));
            assert_ne!(first, second_writer);
            assert!(other_waiter.progress().describe().contains(&second_writer));
            other.update(|tick| {
                tick.statements.sqlite.cache_hits = PersistObservedMetric::Measured { value: 0 }
            });
            let line = other.complete_tick(false, &slow, now).unwrap();
            other_scope.finished = true;
            assert!(line.contains(&second_writer) && !line.contains(&first));
            assert!(line.contains("groups=unavailable") && !line.contains("sessions="));
            assert!(line.contains("cache_hits=0 cache_misses=unavailable"));
        }
        // The writer marks once before collection and again before SQL.
        batch.mark_in_tick();
        let committed = Ok(Vec::new());
        batch.finish_write_with_rows(&delta, &committed, None, None, None);
        assert_eq!(waiter.progress().phase, PersistFencePhase::InTick);
        batch.record_tick(&committed, Some(&slow));
        assert_eq!(waiter.progress().phase, PersistFencePhase::WrittenUnmatched);
        let previous = waiter.progress().describe();
        assert!(
            previous
                .split_once("; last tick ")
                .unwrap()
                .1
                .contains(&first)
        );
        writer.update(|tick| {
            tick.statements.measured = true;
            tick.statements.sessions.statements = 3;
            tick.statements.sessions.fullscan_steps = 4;
            tick.statements.sessions.elapsed_us = 55;
        });
        let line = writer.complete_tick(true, &slow, now).unwrap();
        scope.finished = true;
        drop(scope);
        assert!(line.contains(&first) && line.contains("sessions=55/3/4"));
        assert!(line.contains("transcript_rows=0/0/0"));
        assert!(!line.contains("private-epoch") && !previous.contains("private-epoch"));

        let mut prior_id = first.clone();
        for (number, error, timings) in [
            (
                2,
                anyhow::Error::new(PersistCheckpointMirrorLedgerMismatch),
                slow,
            ),
            (
                3,
                anyhow::Error::new(PersistTranscriptPredecessorChanged),
                PersistTickTimings::default(),
            ),
        ] {
            let mut retry = writer.begin_at_wall(now, wall);
            batch.mark_in_tick();
            let next = current_persist_tick().unwrap().to_string();
            assert_eq!(
                next,
                first.replace("tick_number=1", &format!("tick_number={number}"))
            );
            let check_in_tick = || {
                let during = waiter.progress();
                assert_eq!(during.phase, PersistFencePhase::InTick);
                let before = PersistObserver::tick_id_format_count();
                let ack = during.describe_at(now, false);
                assert_eq!(PersistObserver::tick_id_format_count(), before);
                assert!(ack.starts_with("in a writer tick for "));
                assert!(ack.contains("; last tick ") && ack.contains("commit "));
                assert!(!ack.contains("writer_instance=") && !ack.contains("tick_number="));
                let progress = during.describe();
                assert_eq!(PersistObserver::tick_id_format_count(), before + 2);
                let (active, last) = progress.split_once("; last tick ").unwrap();
                assert!(active.contains(&next) && !active.contains(&prior_id));
                assert!(last.contains(&prior_id) && !last.contains(&next));
            };
            check_in_tick();
            let refused = Err(error);
            batch.finish_write_with_rows(&delta, &refused, None, None, None);
            // Snapshot the precise gap between a refused cut and publishing
            // the completed tick. A concurrent deadline reads this same view.
            check_in_tick();
            batch.record_tick(&refused, Some(&timings));
            let progress = waiter.progress().describe();
            let (waiting, last) = progress.split_once("; last tick ").unwrap();
            assert_eq!(waiting, "accepted, awaiting a writer tick");
            assert!(last.contains(&next) && !progress.contains(&prior_id));
            let line = writer.complete_tick(false, &timings, now);
            retry.finished = true;
            if number == 2 {
                let line = line.unwrap();
                assert!(line.contains(&next) && line.contains("groups=unavailable"));
            } else {
                assert!(line.is_none());
            }
            prior_id = next;
        }
        assert_eq!(writer.snapshot_at(now).recent[2].tick, 3);
        assert_eq!(other.snapshot_at(now).recent[0].tick, 1);
    }

    #[test]
    fn persist_observer_counts_deadline_from_settled_fence() {
        let observer = Arc::new(PersistObserver::default());
        let clock = EngramBudgetClock::scripted();
        let budget = Duration::from_secs(1);
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::TestRunCardsEpoch("epoch".into()),
            clock.now() + budget,
            clock.clone(),
        );
        let scope = observer.begin_at(clock.now());
        assert_eq!(fence.completion.poll_at(clock.now()), None);

        // The deadline passes during proof, before the writer can acknowledge.
        clock.advance(budget);
        fence.finish_acknowledgement(Ok(()), None);
        assert_eq!(waiter.wait(), Err(PersistFenceError::Deadline));
        scope.finish(true, &PersistTickTimings::default());

        let snapshot = serde_json::to_value(observer.snapshot_at(clock.now())).unwrap();
        let attempts = &snapshot["recent"][0]["attempts"]["acknowledge"];
        assert_eq!(attempts["attempts"], 1);
        assert_eq!(attempts["succeeded"], 0);
        assert_eq!(attempts["deadline"], 1);
    }

    #[test]
    fn persist_observer_classifies_unmatched_checks_at_completion() {
        let clock = EngramBudgetClock::scripted();
        let budget = Duration::from_secs(1);
        let observer = Arc::new(PersistObserver::default());
        for (waiter_settles, expected_deadline, expected_pending) in [(false, 0, 1), (true, 1, 0)] {
            let (fence, waiter) = PersistFence::new_with_clock(
                PersistFenceTarget::TestRunCardsEpoch("epoch".into()),
                clock.now() + budget,
                clock.clone(),
            );
            let scope = observer.begin_at(clock.now());
            assert_eq!(fence.completion.poll_at(clock.now()), None);
            if waiter_settles {
                clock.advance(budget);
                assert_eq!(waiter.wait(), Err(PersistFenceError::Deadline));
            }
            fence.observe_acknowledgement(None);
            let result = waiter_settles.then_some(Err(PersistFenceError::Deadline));
            assert_eq!(fence.completion.poll_at(clock.now()), result);
            scope.finish(true, &PersistTickTimings::default());

            let snapshot = serde_json::to_value(observer.snapshot_at(clock.now())).unwrap();
            let recent = snapshot["recent"].as_array().unwrap().last().unwrap();
            let attempts = &recent["attempts"]["acknowledge"];
            assert_eq!(attempts["attempts"], 1);
            assert_eq!(attempts["pending"], expected_pending);
            assert_eq!(attempts["deadline"], expected_deadline);
        }
    }
}
