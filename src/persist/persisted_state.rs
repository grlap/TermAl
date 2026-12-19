// PersistedState + PersistedSessionRecord — the on-disk projections of
// StateInner / SessionRecord used for normalized SQLite persistence.
//
// The "persisted" types are the single source of truth for the disk
// schema: they use `#[serde(rename_all = "camelCase")]`, `#[serde(default)]`,
// and `skip_serializing_if` annotations to keep on-disk state compact
// and explicit about the current storage shape. Every commit_locked() produces a
// PersistedState that gets written to SQLite via src/persist/mod.rs; every
// startup load_state() reads it back and reconstructs StateInner.
//
// Strict validation: missing required fields on load produce an error
// rather than silent defaults (prevents sessions from coming back with
// quietly-broken state — see `validate_persisted_session_fields` and
// the `persisted_state_requires_*` tests in tests/persist.rs).
//
// Extracted from state.rs into its own module so state.rs
// stays focused on the runtime model rather than the serde schema.

use crate::acceptance::{
    EngramEvaluationCheckpoint, EngramNamedRootContinuation, EngramNamedRootSettledKey,
};
use crate::claude::ClaudeOutstandingWork;
use crate::codex::shared_profile::SharedCodexProfile;
use crate::codex::{CodexTerminalArchive, restore_codex_terminal_archive_barrier};
use crate::cold_transcript::ColdTranscriptState;
use crate::coordination::instructions::SessionRoleNoticeState;
use crate::delegations::DelegationInventoryState;
use crate::engram::host_adapter::EngramBudgetClock;
use crate::engram::host_adapter::{
    EngramHostAdapter, EngramRetiredWorkAuthorityGrant, EngramSessionState,
};
use crate::engram::import::EngramImportReconciliationState;
use crate::engram::named_root::{
    EngramNamedRootEndReason, EngramNamedRootJournal, EngramNamedRootReleaseAudit,
    EngramNamedRootReleasePhase, EngramNamedRootReleaseRoute, EngramRootReclamationSchedule,
    EngramWorkNamingHistory, engram_queue_root_cleanup, engram_record_naming_history,
    engram_root_journal,
};
use crate::engram::named_root::{EngramRetainedRunReads, engram_run_retired};
use crate::engram::session_obligations::{
    EngramCheckpointOperation, EngramSessionObligationLedger,
};
use crate::engram::source::{
    EngramSourceSightingOwner, EngramWorkSourceRoot, engram_end_orphaned_work_source_roots,
    source_observation_removal_blocker, source_observation_removal_set,
};
use crate::engram::turn_checks::engram_batch_member_lost_line;
use crate::engram::turn_checks::{EngramCarriedCheck, EngramCarriedLaunchMarker};
use crate::engram::turn_checks::{EngramHazardIndexCache, EngramHost, EngramReportedCommandStarts};
use crate::engram::unadmitted::{
    EngramRuntimeCheckpointBasis, EngramRuntimeClosingJob, EngramRuntimeObservationReport,
    EngramRuntimeObservedTurn, engram_retained_closing_jobs,
};
use crate::engram::verification_record::{
    ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING, TestRunVerificationAck,
};
use crate::federation::diagnostics::FederationDurabilityDiagnostics;
use crate::federation::mailbox::{
    FederationCatalogChildren, FederationMailboxBinding, new_federation_native_creation_id,
};
use crate::federation::registry::FederationState;
use crate::gemini::GeminiConversationState;
use crate::mailboxes::MailboxContinuationCoverage;
use crate::messages::{build_message_positions, normalize_prompt_history};
use crate::opencode::{
    normalize_opencode_effort, normalize_opencode_mode, normalize_opencode_model,
};
use crate::orchestrators::OrchestratorInstance;
use crate::persist::PersistSessionWriteStamp;
use crate::persist::deserialize_engram_import_reconciliation;
use crate::persist::{
    BootStateLoadPhase, BootStateLoadTimings, PersistCollectionDirtyCursor, PersistMetadataCapture,
    PersistMetadataCollectionCapture, PersistMetadataCollectionPatch,
    PersistMetadataCollectionPatches, PersistMetadataStamp, PersistMetadataWatermarks,
    PersistTracked,
};
#[cfg(test)]
use crate::persist::{persist_observe, record_test_metadata_write_stat};
use crate::project_environment::AppliedProjectEnvironment;
use crate::prompt_queue::QueuePauseReason;
use crate::prompt_queue::QueuedPromptDurabilityHold;
use crate::prompt_queue::wait_delivery::{self, StoredWait, WaitRows};
use crate::prompt_queue::{
    DeliveryReceipts, PromptDeliveryDisposition, ProviderHandoffObservations,
    settle_prompt_deliveries_after_load,
};
use crate::prompt_queue::{ProviderCapacityRetry, clear_provider_capacity_retry};
use crate::session::{
    QueuedPromptRecord, SessionBodySequence, SessionRestartRecovery, SessionRuntime,
    sync_codex_thread_state, sync_pending_prompts,
};
use crate::session_waits::{PublishedSessionWaits, SessionIdIndex};
use crate::state::{
    AppState, DurableGeminiConversation, EngramProjectResetFences, SessionRecord, StateInner,
    StateProjectionCache, next_state_lock_epoch, validate_persisted_remote_configs,
};
use crate::test_run::TestRunIndex;
use crate::test_run::{
    RemoteTestRunFacts, TestRunCardRef, TestRunCommandObservation, TestRunCompacted,
    TestRunRegistration, TestRunWaitRecord, test_run_observation_boot,
    test_run_registration_final_observation, test_run_timestamp,
    typed_registration_matches_observation,
};
use crate::turns::AppPreferences;
use crate::wire::{
    Agent, CodexApprovalPolicy, CodexNotice, CodexReasoningEffort, CodexSandboxMode, CodexState,
    DelegationRecord, DelegationWaitRecord, Message, PendingPrompt, Project, Session,
    SessionStatus, WorkspaceLayoutDocument,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

fn clone_persist_metadata_field<T: Clone>(field: &'static str, value: &T) -> T {
    #[cfg(test)]
    persist_observe(|observer| {
        observer.update(|tick| tick.counts.metadata_cloned_fields.push(field));
    });
    #[cfg(not(test))]
    let _ = field;
    value.clone()
}

fn persisted_codex_is_empty(codex: &PersistTracked<CodexState>) -> bool {
    codex.is_empty()
}

/// Tracks persisted state.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedState {
    #[serde(skip)]
    pub(crate) metadata_capture: PersistMetadataCapture,
    #[serde(default)]
    pub(crate) federation: PersistTracked<FederationState>,
    #[serde(default, skip_serializing_if = "persisted_codex_is_empty")]
    pub(crate) codex: PersistTracked<CodexState>,
    #[serde(default)]
    pub(crate) preferences: PersistTracked<AppPreferences>,
    #[serde(default)]
    pub(crate) revision: u64,
    pub(crate) next_session_number: usize,
    pub(crate) next_message_number: u64,
    pub(crate) projects: PersistTracked<Vec<Project>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_retired_work_authority_grants:
        PersistTracked<Vec<EngramRetiredWorkAuthorityGrant>>,
    // Mandatory at the joint reader floor; absent is not an empty ledger.
    pub(crate) engram_session_obligations: PersistTracked<EngramSessionObligationLedger>,
    // Present exactly at the import-reconciliation successor floor (the
    // per-floor inventory enforces it) and decoded strictly; absent means
    // NotActivated. Projected by project_metadata_units, never by serde.
    #[serde(
        default,
        skip_serializing,
        deserialize_with = "deserialize_engram_import_reconciliation"
    )]
    pub(crate) engram_import_reconciliation: PersistTracked<EngramImportReconciliationState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_work_source_roots: PersistTracked<Vec<EngramWorkSourceRoot>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_named_root_journal: PersistTracked<Vec<EngramNamedRootJournal>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_work_naming_history: PersistTracked<Vec<EngramWorkNamingHistory>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_named_root_release_audit: PersistTracked<Vec<EngramNamedRootReleaseAudit>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_source_sightings: PersistTracked<Vec<EngramSourceSightingOwner>>,
    #[serde(
        default,
        skip_serializing_if = "engram_source_root_generation_is_unset"
    )]
    pub(crate) engram_source_root_generation: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) pending_coordination_scope_deletions: PersistTracked<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) pending_response_board_project_detachments: PersistTracked<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) ignored_discovered_codex_thread_ids: PersistTracked<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) orchestrator_instances: PersistTracked<Vec<OrchestratorInstance>>,
    /// Snapshot-only carrier for the normalized `delegations` table.
    /// Delegations are never read from or written into `app_state` metadata.
    #[serde(skip)]
    pub(crate) delegations: Vec<DelegationRecord>,
    #[serde(skip)]
    pub(crate) delegation_inventory: DelegationInventoryState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) delegation_waits: PersistTracked<Vec<StoredWait<DelegationWaitRecord>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) test_run_cards_epoch: PersistTracked<Option<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) test_run_cards: PersistTracked<BTreeMap<String, TestRunCardRef>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) test_run_registrations: PersistTracked<BTreeMap<String, TestRunRegistration>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) test_run_observations: PersistTracked<BTreeMap<String, TestRunCommandObservation>>,
    #[serde(default)]
    pub(crate) test_run_compacted: PersistTracked<BTreeMap<String, TestRunCompacted>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) test_run_waits: PersistTracked<Vec<StoredWait<TestRunWaitRecord>>>,
    #[serde(default)]
    pub(crate) remote_test_run_facts: PersistTracked<BTreeMap<String, RemoteTestRunFacts>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) workspace_layouts: PersistTracked<BTreeMap<String, WorkspaceLayoutDocument>>,
    pub(crate) sessions: Vec<PersistedSessionRecord>,
    /// Runtime-only ids whose normalized SQLite rows failed startup
    /// validation. They are intentionally excluded from the healthy in-memory
    /// model, but synchronous full-snapshot persistence must preserve the
    /// original rows instead of interpreting their absence as deletion.
    #[serde(skip)]
    pub(crate) quarantined_persisted_session_ids: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) quarantined_persisted_delegation_ids: BTreeSet<String>,
}

impl Clone for PersistedState {
    fn clone(&self) -> Self {
        let mut cloned = self.metadata_only();
        cloned.sessions = self.sessions.clone();
        cloned.delegations = self.delegations.clone();
        cloned
    }
}

impl PersistedState {
    pub(crate) fn metadata_collection_is_omitted(&self, field: &str) -> bool {
        if !self.metadata_capture.omits(field) {
            return false;
        }
        // An explicitly edited captured image is also a writer input. Its
        // mutable borrow promotes even an empty replacement to a selected
        // collection; metadata_only/Clone preserve that generation.
        let current = self.metadata_collection_stamp(field);
        self.metadata_capture
            .collections
            .as_ref()
            .is_some_and(|capture| capture.image_stamps.get(field) == current.as_ref())
    }

    pub(crate) fn metadata_collection_patch(
        &self,
        field: &str,
    ) -> Option<&PersistMetadataCollectionPatch> {
        let capture = self.metadata_capture.collections.as_ref()?;
        let patch = capture.patches.get(field)?;
        let current = self.metadata_collection_stamp(field);
        (capture.image_stamps.get(field) == current.as_ref()).then_some(patch)
    }

    pub(crate) fn metadata_collection_is_patched(&self, field: &str) -> bool {
        self.metadata_collection_patch(field).is_some()
    }

    /// True when a captured per-entry patch container was mutated in place
    /// (same `PersistTracked` container, different generation) rather than
    /// replaced with an explicit complete collection. Projecting such a sparse
    /// field as a full replacement would silently delete untouched durable
    /// entries or shift array ordinals, so writers refuse it atomically and
    /// force a full recapture.
    pub(crate) fn metadata_collection_patch_mutated_in_place(&self, field: &str) -> bool {
        let Some(capture) = self.metadata_capture.collections.as_ref() else {
            return false;
        };
        if !capture.patches.contains_key(field) {
            return false;
        }
        let Some(image_stamp) = capture.image_stamps.get(field) else {
            return true;
        };
        let Some(current) = self.metadata_collection_stamp(field) else {
            return true;
        };
        &current != image_stamp && image_stamp.same_container(&current)
    }

    pub(crate) fn metadata_collection_stamp(&self, field: &str) -> Option<PersistMetadataStamp> {
        Some(match field {
            "federation" => self.federation.stamp(),
            "codex" => self.codex.stamp(),
            "preferences" => self.preferences.stamp(),
            "projects" => self.projects.stamp(),
            "engramRetiredWorkAuthorityGrants" => self.engram_retired_work_authority_grants.stamp(),
            "engramSessionObligations" => self.engram_session_obligations.stamp(),
            "engramWorkSourceRoots" => self.engram_work_source_roots.stamp(),
            "engramNamedRootJournal" => self.engram_named_root_journal.stamp(),
            "engramWorkNamingHistory" => self.engram_work_naming_history.stamp(),
            "engramNamedRootReleaseAudit" => self.engram_named_root_release_audit.stamp(),
            "engramSourceSightings" => self.engram_source_sightings.stamp(),
            "engramImportReconciliation" => self.engram_import_reconciliation.stamp(),
            "pendingCoordinationScopeDeletions" => {
                self.pending_coordination_scope_deletions.stamp()
            }
            "pendingResponseBoardProjectDetachments" => {
                self.pending_response_board_project_detachments.stamp()
            }
            "ignoredDiscoveredCodexThreadIds" => self.ignored_discovered_codex_thread_ids.stamp(),
            "orchestratorInstances" => self.orchestrator_instances.stamp(),
            "delegationWaits" => self.delegation_waits.stamp(),
            "testRunCardsEpoch" => self.test_run_cards_epoch.stamp(),
            "testRunCards" => self.test_run_cards.stamp(),
            "testRunRegistrations" => self.test_run_registrations.stamp(),
            "testRunObservations" => self.test_run_observations.stamp(),
            "testRunCompacted" => self.test_run_compacted.stamp(),
            "testRunWaits" => self.test_run_waits.stamp(),
            "remoteTestRunFacts" => self.remote_test_run_facts.stamp(),
            "workspaceLayouts" => self.workspace_layouts.stamp(),
            _ => return None,
        })
    }
    /// Builds the metadata-only value from inner.
    ///
    /// Keep field-list in sync with [`Self::metadata_only`], which
    /// produces the same shape but clones from an existing
    /// `PersistedState` rather than a `StateInner`. Adding a new
    /// top-level field to `PersistedState` requires updating both —
    /// missing one would silently drop the field from either the
    /// snapshot-from-inner path or the synchronous persist fallback
    /// path.
    pub(crate) fn metadata_from_inner(inner: &StateInner) -> Self {
        Self::capture_metadata(inner, false)
    }

    pub(crate) fn metadata_delta_from_inner(inner: &StateInner) -> Self {
        Self::capture_metadata(inner, true)
    }

    fn capture_metadata(inner: &StateInner, changed_only: bool) -> Self {
        // Snapshot the predecessor and the small stamp map together, then let
        // the writer publish while payload clones run under StateInner.
        let (metadata_capture, watermarks, cursors, adopted_obligation_units) = {
            let watermarks = inner
                .metadata_watermarks
                .lock()
                .expect("metadata watermarks poisoned");
            (
                PersistMetadataCapture::new(inner.metadata_predecessor.clone()),
                if changed_only {
                    watermarks.stamps.clone()
                } else {
                    Default::default()
                },
                if changed_only {
                    watermarks.collection_cursors.clone()
                } else {
                    Default::default()
                },
                if changed_only {
                    watermarks.obligation_units.clone()
                } else {
                    None
                },
            )
        };
        let mut selected = PersistMetadataWatermarks::new();
        let mut selected_cursors = BTreeMap::<&'static str, PersistCollectionDirtyCursor>::new();
        let mut omitted = BTreeSet::new();
        let mut patches = PersistMetadataCollectionPatches::new();
        macro_rules! collection {
            ($field:literal, $value:expr $(,)?) => {
                collection!($field, $value, Default::default())
            };
            ($field:literal, $value:expr, $placeholder:expr $(,)?) => {{
                let collection = $value;
                let stamp = collection.stamp();
                if changed_only && watermarks.get($field) == Some(&stamp) {
                    omitted.insert($field);
                    $placeholder
                } else {
                    selected.insert($field, stamp);
                    clone_persist_metadata_field($field, &**collection).into()
                }
            }};
        }
        macro_rules! patchable_map {
            ($field:literal, $value:expr $(,)?) => {{
                let collection = $value;
                let stamp = collection.stamp();
                let cursor = PersistCollectionDirtyCursor::Map(collection.dirty_epoch());
                if changed_only && watermarks.get($field) == Some(&stamp) {
                    omitted.insert($field);
                    Default::default()
                } else if changed_only
                    && watermarks
                        .get($field)
                        .is_some_and(|watermark| watermark.same_container(&stamp))
                    && let Some(PersistCollectionDirtyCursor::Map(since)) = cursors.get($field)
                    && let Ok(Some(dirty_keys)) = collection.dirty_keys_since(*since)
                    && !dirty_keys.is_empty()
                {
                    #[cfg(test)]
                    persist_observe(|observer| {
                        observer.update(|tick| tick.counts.metadata_cloned_fields.push($field));
                    });
                    let mut upserted = BTreeMap::new();
                    let mut removed_keys = Vec::new();
                    for key in dirty_keys {
                        if let Some(entry) = collection.get(&key) {
                            upserted.insert(key, entry.clone());
                        } else {
                            removed_keys.push(key);
                        }
                    }
                    removed_keys.sort();
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| {
                        stats.patch_captures += 1;
                        stats.entries_cloned += upserted.len();
                    });
                    selected.insert($field, stamp);
                    selected_cursors.insert($field, cursor);
                    patches.insert(
                        $field,
                        PersistMetadataCollectionPatch::Map {
                            total_len: collection.len(),
                            removed_keys,
                        },
                    );
                    upserted.into()
                } else {
                    selected.insert($field, stamp);
                    selected_cursors.insert($field, cursor);
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| {
                        stats.full_collection_clones += 1;
                        stats.entries_cloned += collection.len();
                        if changed_only && watermarks.contains_key($field) {
                            stats.patch_fallbacks += 1;
                        }
                    });
                    clone_persist_metadata_field($field, &**collection).into()
                }
            }};
        }
        macro_rules! patchable_vec {
            ($field:literal, $value:expr $(,)?) => {{
                let collection = $value;
                let stamp = collection.stamp();
                let cursor = PersistCollectionDirtyCursor::Vec {
                    epoch: collection.dirty_epoch(),
                    len: collection.len(),
                };
                if changed_only && watermarks.get($field) == Some(&stamp) {
                    omitted.insert($field);
                    Default::default()
                } else if changed_only
                    && watermarks
                        .get($field)
                        .is_some_and(|watermark| watermark.same_container(&stamp))
                    && let Some(PersistCollectionDirtyCursor::Vec {
                        epoch: since,
                        len: old_len,
                    }) = cursors.get($field)
                    && collection.len() >= *old_len
                    && let Ok(Some(dirty_indices)) = collection.dirty_indices_since(*since)
                    && !dirty_indices.is_empty()
                    && dirty_indices.iter().all(|&index| index < collection.len())
                    && (*old_len..collection.len())
                        .all(|index| dirty_indices.binary_search(&index).is_ok())
                {
                    #[cfg(test)]
                    persist_observe(|observer| {
                        observer.update(|tick| tick.counts.metadata_cloned_fields.push($field));
                    });
                    let mut upserted = Vec::with_capacity(dirty_indices.len());
                    for &index in &dirty_indices {
                        upserted.push(collection[index].clone());
                    }
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| {
                        stats.patch_captures += 1;
                        stats.entries_cloned += upserted.len();
                    });
                    selected.insert($field, stamp);
                    selected_cursors.insert($field, cursor);
                    patches.insert(
                        $field,
                        PersistMetadataCollectionPatch::Vec {
                            total_len: collection.len(),
                            indices: dirty_indices,
                            truncate_tail: None,
                        },
                    );
                    upserted.into()
                } else {
                    selected.insert($field, stamp);
                    selected_cursors.insert($field, cursor);
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| {
                        stats.full_collection_clones += 1;
                        stats.entries_cloned += collection.len();
                        if changed_only && watermarks.contains_key($field) {
                            stats.patch_fallbacks += 1;
                        }
                    });
                    clone_persist_metadata_field($field, &**collection).into()
                }
            }};
        }
        macro_rules! wait_collection {
            ($field:literal,$waits:ident,$markers:ident) => {{
                let pending: PersistTracked<Vec<_>> = collection!($field, &inner.$waits);
                if omitted.contains($field) {
                    Default::default()
                } else {
                    wait_delivery::capture(
                        pending.into_iter().collect(),
                        &inner.wait_rows.$markers,
                        |wait| &wait.id,
                    )
                    .into()
                }
            }};
        }
        let mut metadata = Self {
            metadata_capture,
            federation: collection!("federation", &inner.federation),
            codex: collection!("codex", &inner.codex),
            preferences: collection!("preferences", &inner.preferences),
            revision: inner.revision,
            next_session_number: inner.next_session_number,
            next_message_number: inner.next_message_number,
            projects: collection!("projects", &inner.projects),
            engram_retired_work_authority_grants: collection!(
                "engramRetiredWorkAuthorityGrants",
                &inner.engram_retired_work_authority_grants,
            ),
            engram_work_source_roots: collection!(
                "engramWorkSourceRoots",
                &inner.engram_work_source_roots,
            ),
            engram_named_root_journal: patchable_vec!(
                "engramNamedRootJournal",
                &inner.engram_named_root_journal,
            ),
            engram_work_naming_history: patchable_vec!(
                "engramWorkNamingHistory",
                &inner.engram_work_naming_history,
            ),
            engram_named_root_release_audit: patchable_vec!(
                "engramNamedRootReleaseAudit",
                &inner.engram_named_root_release_audit,
            ),
            engram_source_sightings: patchable_vec!(
                "engramSourceSightings",
                &inner.engram_source_sightings,
            ),
            engram_session_obligations: collection!(
                "engramSessionObligations",
                &inner.engram_session_obligations,
                EngramSessionObligationLedger::empty().into(),
            ),
            // A reference count, never a journal copy, under the state lock;
            // an unchanged journal is omitted from a delta capture.
            engram_import_reconciliation: collection!(
                "engramImportReconciliation",
                &inner.engram_import_reconciliation,
            ),
            engram_source_root_generation: inner.engram_source_root_generation,
            pending_coordination_scope_deletions: collection!(
                "pendingCoordinationScopeDeletions",
                &inner.pending_coordination_scope_deletions,
            ),
            pending_response_board_project_detachments: collection!(
                "pendingResponseBoardProjectDetachments",
                &inner.pending_response_board_project_detachments,
            ),
            ignored_discovered_codex_thread_ids: collection!(
                "ignoredDiscoveredCodexThreadIds",
                &inner.ignored_discovered_codex_thread_ids,
            ),
            orchestrator_instances: collection!(
                "orchestratorInstances",
                &inner.orchestrator_instances,
            ),
            delegations: Vec::new(),
            delegation_inventory: inner.delegation_inventory.clone(),
            delegation_waits: wait_collection!("delegationWaits", delegation_waits, delegations),
            test_run_cards_epoch: collection!("testRunCardsEpoch", &inner.test_run_cards_epoch),
            test_run_cards: collection!("testRunCards", &inner.test_run_cards),
            test_run_registrations: patchable_map!(
                "testRunRegistrations",
                &inner.test_run_registrations,
            ),
            test_run_observations: patchable_map!(
                "testRunObservations",
                &inner.test_run_observations,
            ),
            test_run_compacted: patchable_map!("testRunCompacted", &inner.test_run_compacted,),
            test_run_waits: wait_collection!("testRunWaits", test_run_waits, tests),
            remote_test_run_facts: collection!("remoteTestRunFacts", &inner.remote_test_run_facts),
            workspace_layouts: collection!("workspaceLayouts", &inner.workspace_layouts,),
            sessions: Vec::new(),
            quarantined_persisted_session_ids: inner.quarantined_persisted_session_ids.clone(),
            quarantined_persisted_delegation_ids: inner
                .quarantined_persisted_delegation_ids
                .clone(),
        };
        let image_stamps = selected
            .keys()
            .chain(omitted.iter())
            .map(|field| {
                (
                    *field,
                    metadata
                        .metadata_collection_stamp(field)
                        .expect("metadata collection field"),
                )
            })
            .collect();
        let adopted_obligation_units = omitted
            .contains("engramSessionObligations")
            .then_some(adopted_obligation_units)
            .flatten();
        // Full source snapshots also publish their written stamps. Otherwise
        // restoring a wrapper after a synchronous write could match an older
        // watermark even though that write persisted different content.
        metadata.metadata_capture.collections = Some(PersistMetadataCollectionCapture {
            watermarks: inner.metadata_watermarks.clone(),
            selected,
            selected_cursors,
            omitted,
            patches,
            image_stamps,
            adopted_obligation_units,
        });
        metadata
    }

    /// Returns a metadata-only copy of this persisted state with empty
    /// `sessions` and `delegations` vecs.
    ///
    /// Used by the synchronous persist path
    /// (`persist_locked_state_to_sqlite`) to serialize the
    /// normalized metadata units without the sessions or delegation
    /// payloads. The
    /// previous `persisted.clone(); metadata.sessions.clear();`
    /// pattern deep-cloned every session transcript just to drop the
    /// clone, which is wasteful for long transcripts. Cloning the
    /// metadata fields explicitly avoids that waste while keeping the
    /// call-site shape unchanged.
    ///
    /// Keep field-list in sync with [`Self::metadata_from_inner`]
    /// — the two methods produce the same shape from different
    /// source types (a `StateInner` vs. a sibling `PersistedState`).
    /// Adding a new top-level field to `PersistedState` requires
    /// updating both.
    pub(crate) fn metadata_only(&self) -> Self {
        Self {
            metadata_capture: self.metadata_capture.clone(),
            federation: self.federation.snapshot_clone(),
            codex: self.codex.snapshot_clone(),
            preferences: self.preferences.snapshot_clone(),
            revision: self.revision,
            next_session_number: self.next_session_number,
            next_message_number: self.next_message_number,
            projects: self.projects.snapshot_clone(),
            engram_retired_work_authority_grants: self
                .engram_retired_work_authority_grants
                .snapshot_clone(),
            engram_work_source_roots: self.engram_work_source_roots.snapshot_clone(),
            engram_named_root_journal: self.engram_named_root_journal.snapshot_clone(),
            engram_work_naming_history: self.engram_work_naming_history.snapshot_clone(),
            engram_named_root_release_audit: self.engram_named_root_release_audit.snapshot_clone(),
            engram_source_sightings: self.engram_source_sightings.snapshot_clone(),
            engram_session_obligations: self.engram_session_obligations.snapshot_clone(),
            engram_import_reconciliation: self.engram_import_reconciliation.snapshot_clone(),
            engram_source_root_generation: self.engram_source_root_generation,
            pending_coordination_scope_deletions: self
                .pending_coordination_scope_deletions
                .snapshot_clone(),
            pending_response_board_project_detachments: self
                .pending_response_board_project_detachments
                .snapshot_clone(),
            ignored_discovered_codex_thread_ids: self
                .ignored_discovered_codex_thread_ids
                .snapshot_clone(),
            orchestrator_instances: self.orchestrator_instances.snapshot_clone(),
            delegations: Vec::new(),
            delegation_inventory: self.delegation_inventory.clone(),
            delegation_waits: self.delegation_waits.snapshot_clone(),
            test_run_cards_epoch: self.test_run_cards_epoch.snapshot_clone(),
            test_run_cards: self.test_run_cards.snapshot_clone(),
            test_run_registrations: self.test_run_registrations.snapshot_clone(),
            test_run_observations: self.test_run_observations.snapshot_clone(),
            test_run_compacted: self.test_run_compacted.snapshot_clone(),
            test_run_waits: self.test_run_waits.snapshot_clone(),
            remote_test_run_facts: self.remote_test_run_facts.snapshot_clone(),
            workspace_layouts: self.workspace_layouts.snapshot_clone(),
            sessions: Vec::new(),
            quarantined_persisted_session_ids: self.quarantined_persisted_session_ids.clone(),
            quarantined_persisted_delegation_ids: self.quarantined_persisted_delegation_ids.clone(),
        }
    }

    /// Builds the value from inner.
    pub(crate) fn from_inner(inner: &StateInner) -> Self {
        let mut persisted = Self::metadata_from_inner(inner);
        // A pending/failed inventory cannot supply an authoritative row value
        // or absence. Even a conflicting in-memory writer must not replace
        // durable history through this full-snapshot fallback.
        if inner.delegation_inventory_complete() {
            persisted.delegations = (*inner.delegations).clone();
        }
        persisted.sessions = inner
            .sessions
            .iter()
            .filter(|record| {
                !inner.delegation_inventory_complete()
                    || !record.hidden
                    || source_observation_removal_blocker(
                        inner,
                        &source_observation_removal_set(inner, &record.session.id),
                    )
                    .is_some()
            })
            .map(PersistedSessionRecord::from_record)
            .collect();
        persisted
    }

    /// Converts the value into inner.
    #[cfg(test)]
    pub(crate) fn into_inner(self) -> Result<StateInner> {
        self.into_inner_with_boot_timings(&mut BootStateLoadTimings::new(false))
    }

    pub(crate) fn into_inner_with_boot_timings(
        self,
        timings: &mut BootStateLoadTimings,
    ) -> Result<StateInner> {
        // Includes obligation and checkpoint-mirror validation before conversion.
        let session_timing = timings.scoped(BootStateLoadPhase::SessionRebuild);
        self.engram_session_obligations.validate()?;
        // Historical mirrors are validated before any row is converted. They
        // remain passive JSON and cannot reconstruct dispatch ownership.
        let mut wait_rows = WaitRows::default();
        let mut consumed_carried_launch_indices = Vec::new();
        let sessions = self
            .sessions
            .into_iter()
            .enumerate()
            .map(|(index, persisted)| {
                if let Some(raw) = persisted
                    .checkpoint_mirror()
                    .filter(|value| !value.is_null())
                {
                    let mirror: EngramCheckpointOperation = serde_json::from_value(raw.clone())?;
                    if mirror.protection.local_session_id != persisted.session.id
                        || !self
                            .engram_session_obligations
                            .checkpoint_operations
                            .iter()
                            .any(|operation| {
                                serde_json::to_value(operation).ok().as_ref() == Some(raw)
                            })
                    {
                        bail!("Checkpoint mirror lacks its canonical original during restore");
                    }
                }
                let consumed_carried_launches = !persisted.engram_carried_launches.is_empty();
                let record = persisted.into_record()?;
                wait_rows.remember_loaded_waits(&record);
                if consumed_carried_launches && record.is_local_session() {
                    consumed_carried_launch_indices.push(index);
                }
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        drop(session_timing);
        let _derived_timing = timings.scoped(BootStateLoadPhase::DerivedRebuild);
        let terminal_unbound_registrations: HashSet<_> = self
            .test_run_registrations
            .values()
            .filter(|registration| {
                test_run_registration_final_observation(
                    registration,
                    &self.test_run_observations,
                    None,
                )
                .is_some()
            })
            .map(|registration| registration.run_id.clone())
            .collect();
        let mut preferences = self.preferences;
        let validated_remotes =
            validate_persisted_remote_configs(std::mem::take(&mut preferences.remotes))?;
        preferences.remotes = validated_remotes;
        // A restored release record was committed, so it reserves no slot;
        // a legacy intent whose root is retained is dropped. An explicitly
        // enqueued canonical intent instead retains its exact audit/owner,
        // unacknowledged, for replay; the selection already counts its slot.
        // A removed canonical record is kept only
        // if a retirement notice of its selection names its own transition:
        // otherwise another owner retired it. One whose retirement is
        // committed but not yet published stays pending, so the identical
        // request still resumes and publishes it; its unpublished
        // retirement reserves the slot meanwhile.
        let engram_named_root_release_audit: Vec<_> = self
            .engram_named_root_release_audit
            .into_iter()
            .filter_map(|record| {
                if self.engram_work_source_roots.contains(&record.selection) {
                    return (record.route == EngramNamedRootReleaseRoute::Canonical.label()
                        && record.phase == Some(EngramNamedRootReleasePhase::Enqueued)
                        && record.authority_owner.is_some())
                    .then_some(EngramNamedRootReleaseAudit {
                        acknowledged: false,
                        ..record
                    });
                }
                if record.route != EngramNamedRootReleaseRoute::Canonical.label() {
                    return Some(EngramNamedRootReleaseAudit {
                        acknowledged: true,
                        ..record
                    });
                }
                let owner = record.authority_owner.as_deref()?;
                let published = self
                    .engram_work_naming_history
                    .iter()
                    .flat_map(|history| &history.retirements)
                    .find(|notice| {
                        notice.selection == record.selection
                            && notice.owner.as_deref() == Some(owner)
                    })?
                    .published;
                Some(EngramNamedRootReleaseAudit {
                    acknowledged: record.acknowledged || published,
                    ..record
                })
            })
            .collect();
        let delegation_catalog_children =
            FederationCatalogChildren::from_records(&self.delegations);
        let sessions: crate::SessionSequence = sessions.into();
        let session_id_index = SessionIdIndex::from_sessions(&sessions);
        let hidden_retention_dirty = sessions.iter().any(|record| record.hidden);
        let mut inner = StateInner {
            metadata_predecessor: self.metadata_capture.known.clone(),
            metadata_watermarks: Arc::default(),
            state_projection_cache: Mutex::new(StateProjectionCache::default()),
            state_lock_epoch: next_state_lock_epoch(),
            federation: self.federation,
            federation_durable: true,
            federation_durability_diagnostics: FederationDurabilityDiagnostics::new(
                true,
                "state_restored",
            ),
            federation_continuity_lost: false,
            federation_attestation: HashMap::new(),
            codex: self.codex,
            engram_host_adapter: Arc::new(EngramHostAdapter::default()),
            engram_budget_clock: EngramBudgetClock::default(),
            #[cfg(test)]
            engram_budget_clock_selected: false,
            #[cfg(test)]
            engram_budget_clock_snapshots: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_engram_authority_ack_boundary: None,
            #[cfg(test)]
            test_delegation_child_admission_stall: None,
            engram_declared_project_ids: HashSet::new(),
            engram_declaration_checked_project_ids: HashSet::new(),
            engram_project_resets: EngramProjectResetFences::default(),
            preferences,
            revision: self.revision,
            next_session_number: self.next_session_number,
            next_message_number: self.next_message_number,
            projects: self.projects.into(),
            engram_retired_work_authority_grants: self.engram_retired_work_authority_grants.into(),
            engram_work_source_roots: self.engram_work_source_roots.into(),
            engram_named_root_journal: self.engram_named_root_journal.into(),
            #[cfg(test)]
            test_engram_named_root_journal_limit: None,
            engram_work_naming_history: self.engram_work_naming_history.into(),
            engram_named_root_release_audit: engram_named_root_release_audit.into(),
            engram_source_sightings: self.engram_source_sightings.into(),
            engram_session_obligations: self.engram_session_obligations,
            engram_import_reconciliation: self.engram_import_reconciliation.into(),
            engram_root_read_cursor: BTreeMap::new(),
            engram_authority_read_cursor: BTreeMap::new(),
            engram_retained_run_reads: EngramRetainedRunReads::default(),
            engram_reported_command_starts: EngramReportedCommandStarts::default(),
            engram_root_reclamation: EngramRootReclamationSchedule::default(),
            engram_source_root_generation: self.engram_source_root_generation,
            pending_coordination_scope_deletions: self.pending_coordination_scope_deletions.into(),
            pending_response_board_project_detachments: self
                .pending_response_board_project_detachments
                .into(),
            ignored_discovered_codex_thread_ids: self.ignored_discovered_codex_thread_ids.into(),
            remote_applied_revisions: HashMap::new(),
            remote_snapshot_applied_revisions: HashMap::new(),
            remote_session_transcript_applied_revisions: HashMap::new(),
            remote_ignored_non_native_session_ids: HashMap::new(),
            remote_confirmed_native_session_ids: HashMap::new(),
            orchestrator_instances: self.orchestrator_instances.into(),
            delegations: self.delegations.into(),
            delegation_inventory: self.delegation_inventory,
            delegation_followup_admissions: HashMap::new(),
            acceptance_evaluation_submissions_in_flight: HashMap::new(),
            in_flight_delegation_review_submissions: HashMap::new(),
            delegation_review_recovery_probe_generations: HashMap::new(),
            acceptance_evidence_recovery: HashMap::new(),
            review_packet_retention_failures: HashMap::new(),
            acceptance_source_captures_live: Arc::default(),
            engram_turn_basis_captures_live: Arc::default(),
            workspace_watch_live_roots: Arc::default(),
            #[cfg(test)]
            test_engram_source_capture: None,
            #[cfg(test)]
            test_observation_source_owner: None,
            #[cfg(test)]
            test_declared_run_snapshot: None,
            #[cfg(test)]
            test_declared_run_clock: None,
            #[cfg(test)]
            test_declared_run_source: None,
            #[cfg(test)]
            test_native_source_owner_metadata: None,
            #[cfg(test)]
            test_acceptance_source_owner_capture: None,
            engram_source_root_validations_live: Arc::default(),
            // An epoch loaded from disk is already durable.
            test_runs: TestRunIndex {
                registered: self
                    .test_run_registrations
                    .iter()
                    .filter(|(run_id, registration)| {
                        registration.causal_binding.as_ref().is_none_or(|binding| {
                            registration.typed_launch_admitted
                                && *run_id == &registration.run_id
                                && self
                                    .test_run_observations
                                    .get(binding.execution_id())
                                    .is_some_and(|observation| {
                                        typed_registration_matches_observation(
                                            registration,
                                            observation,
                                        )
                                    })
                        })
                    })
                    .map(|(run_id, _)| run_id.clone())
                    .collect(),
                observations_durable: self.test_run_observations.keys().cloned().collect(),
                compactions_durable: self.test_run_compacted.keys().cloned().collect(),
                cards_enabled: self.test_run_cards_epoch.is_some(),
                ..TestRunIndex::default()
            },
            test_run_cards_epoch: self.test_run_cards_epoch,
            // Process-local; the producer's first look finds it again.
            test_run_unassociated_receipts: HashMap::new(),
            test_run_record_pending: HashMap::new(),
            test_run_look_sequence: 0,
            boot_queue_predecessors_ready: false,
            boot_initial_recovery_phase_complete: false,
            boot_mailbox_recovery_failed_sessions: BTreeMap::new(),
            boot_mailbox_recovery_retry_in_flight: HashSet::new(),
            next_boot_all_unread_proof_attempt_id: 0,
            boot_all_unread_row_proofs: BTreeMap::new(),
            persist_tick_signal: Arc::new((Mutex::new(0), std::sync::Condvar::new())),
            engram_naming_in_flight: HashMap::new(),
            engram_post_naming_boot_wakes: BTreeSet::new(),
            boot_deferred_ordinary_wakes: BTreeMap::new(),
            wait_behind_predecessor_wakes: HashMap::new(),
            next_in_flight_wait_behind_predecessor_token: 0,
            in_flight_wait_behind_predecessor_wakes: HashMap::new(),
            next_pending_wait_withdrawal_barrier_token: 0,
            pending_wait_withdrawal_barriers: HashMap::new(),
            failed_wait_withdrawal_predecessors: HashMap::new(),
            deferred_failed_withdrawal_prunes: HashMap::new(),
            wait_predecessor_dependencies: HashMap::new(),
            #[cfg(test)]
            test_boot_workflow_retry_settled_tx: None,
            #[cfg(test)]
            test_codex_model_discovery_wait_without_timeout: false,
            test_run_scan_generation: 0,
            test_run_record_final_at_scan: HashMap::new(),
            test_run_record_bodies_built: HashSet::new(),
            test_run_record_looks_in_flight: HashMap::new(),
            test_run_record_look_published: HashMap::new(),
            test_run_record_wait_follow_up_after: HashMap::new(),
            // Check final state-file copies once for a lost write. Runs whose
            // receipt became final because their directory is gone have no copy.
            test_run_unmirrored_settlements: self
                .test_run_registrations
                .values()
                .chain(
                    self.test_run_compacted
                        .values()
                        .filter_map(|row| row.registration.as_ref()),
                )
                .filter(|registration| match &registration.verification_record {
                    Some(TestRunVerificationAck::Settled { .. }) => true,
                    Some(TestRunVerificationAck::Unassociated { reason, .. }) => {
                        reason != ENGRAM_VERIFICATION_RUN_DIRECTORY_MISSING
                    }
                    _ => false,
                })
                .map(|registration| registration.run_id.clone())
                .collect(),
            test_run_compacted: self
                .test_run_compacted
                .into_iter()
                .map(|(id, mut row)| {
                    for observation in &mut row.observations {
                        test_run_observation_boot(observation);
                    }
                    (id, row)
                })
                .collect(),
            test_run_observations: self
                .test_run_observations
                .into_iter()
                .map(|(id, mut row)| {
                    test_run_observation_boot(&mut row);
                    (id, row)
                })
                .collect(),
            test_run_registrations: self
                .test_run_registrations
                .into_iter()
                .map(|(id, mut registration)| {
                    registration.restore_plain_writer(&id);
                    if !terminal_unbound_registrations.contains(&id) {
                        registration
                            .monitoring_interrupted_at
                            .get_or_insert_with(test_run_timestamp);
                    }
                    (id, registration)
                })
                .collect(),
            pending_retired_check_receipts: HashMap::new(),
            retired_check_note_writes: HashSet::new(),
            // The map is written with the metadata, but a card's transcript
            // row can be deferred to a later persist tick, so after a restart
            // the transcript is the authority: the flags are re-derived by the
            // first scan (every entry is checked, and every failed carded run's
            // excerpt is read again).
            test_run_cards: self
                .test_run_cards
                .into_iter()
                .map(|(run_id, card)| {
                    (
                        run_id,
                        TestRunCardRef {
                            terminal: false,
                            failure_detail_version: None,
                            ..card
                        },
                    )
                })
                .collect(),
            test_run_waits: WaitRows::restore(self.test_run_waits, &mut wait_rows.tests).into(),
            remote_test_run_facts: self.remote_test_run_facts.into(),
            delegation_waits: WaitRows::restore(self.delegation_waits, &mut wait_rows.delegations)
                .into(),
            wait_rows,
            delegation_mutation_stamps: BTreeMap::new(),
            delegation_stamps_by_stamp: BTreeSet::new(),
            session_mutation_stamps: HashMap::new(),
            session_stamps_by_stamp: BTreeSet::new(),
            hidden_retention_dirty,
            delegation_catalog_children: Mutex::new(delegation_catalog_children),
            removed_delegation_ids: BTreeMap::new(),
            running_read_only_delegations: BTreeSet::new(),
            cold_transcripts: ColdTranscriptState::default(),
            workspace_layouts: self.workspace_layouts.into(),
            sessions,
            session_id_index: Mutex::new(session_id_index),
            published_session_waits: Mutex::new(PublishedSessionWaits::default()),
            unpersisted_verification_ack_overrides: Mutex::new(HashMap::new()),
            quarantined_persisted_session_ids: self.quarantined_persisted_session_ids,
            quarantined_persisted_delegation_ids: self.quarantined_persisted_delegation_ids,
            // Mutation stamps are in-memory only — start at `0` on each
            // process lifetime. The persist thread's watermark also
            // starts at `0`; actual load repairs are stamped below.
            last_mutation_stamp: 0,
            removed_session_ids: Vec::new(),
            claude_orphaned_work: Vec::new(),
            engram_hazard_index: EngramHazardIndexCache::default(),
            settings_persist_dirty: false,
            remote_settings_persist_dirty: false,
            remote_delta_persist_dirty: false,
        };
        // Loading consumes durable carried-launch markers into a one-time
        // restart notice. Persist their removal even for an otherwise Idle
        // session; untouched rows remain outside the first persist delta.
        for index in consumed_carried_launch_indices {
            inner
                .stamp_session_at_index(index)
                .expect("restored session index should be valid");
        }
        let persisted_non_running_session_ids = inner
            .sessions
            .iter()
            .filter(|record| {
                !matches!(
                    record.session.status,
                    SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
                )
            })
            .map(|record| record.session.id.clone())
            .collect::<HashSet<_>>();
        inner.normalize_local_paths();
        inner.validate_projects_consistent()?;
        inner.recover_interrupted_sessions();
        if inner.delegation_inventory_complete() {
            inner.repair_delegation_child_session_links();
        }
        inner.rebuild_running_read_only_delegations();
        // Recover marker-only rows before Workflow removes stopped continuations.
        wait_delivery::recover(&mut inner);
        inner.normalize_orchestrator_instances_with_persisted_non_running(
            &persisted_non_running_session_ids,
        );
        // A new source-root name is numbered above every stored one, the
        // orphans' too (an evaluation may still record one), whatever a state
        // written before the counter was kept says.
        inner.engram_source_root_generation = inner
            .engram_work_source_roots
            .iter()
            .map(|entry| entry.generation)
            .chain(inner.engram_named_root_journal.iter().flat_map(|journal| {
                journal
                    .confirmed
                    .iter()
                    .map(|(event, _)| event.root.generation)
                    .chain(journal.pending.iter().map(|event| event.root.generation))
            }))
            .fold(inner.engram_source_root_generation, u64::max);
        // Migrate retained confirmed history without giving legacy evaluator
        // seeds a new token. Their absent request fence remains unavailable.
        let history_roots = inner
            .engram_work_source_roots
            .iter()
            .cloned()
            .chain(
                inner
                    .engram_named_root_journal
                    .iter()
                    .filter_map(|journal| {
                        journal
                            .confirmed
                            .as_ref()
                            .map(|(event, _)| event.root.clone())
                    }),
            )
            .collect::<Vec<_>>();
        for root in history_roots {
            engram_record_naming_history(&mut inner, &root.store, &root.work_id, root.generation);
        }
        // A work's source root whose naming session did not survive has
        // nobody left who named it (`engram/source/roots.rs`). A session
        // whose row was quarantined still exists: its row is kept, and it may
        // load again once repaired.
        let session_ids = inner
            .sessions
            .iter()
            .map(|record| record.session.id.clone())
            .chain(inner.quarantined_persisted_session_ids.iter().cloned())
            .collect::<HashSet<_>>();
        for root in &inner.engram_work_source_roots {
            // A retired run's journal was settled with it and stays settled
            // (engram/named_root/retained_runs.rs); no cleanup reopens it.
            let retired = engram_root_journal(
                &inner.engram_named_root_journal,
                &root.store,
                &root.claim_id,
            )
            .and_then(|journal| journal.read_binding.as_ref())
            .is_some_and(|binding| {
                engram_run_retired(&inner.engram_work_naming_history, &root.store, binding)
            });
            if !session_ids.contains(&root.named_by_session) && !retired {
                engram_queue_root_cleanup(
                    &mut inner.engram_named_root_journal,
                    root,
                    EngramNamedRootEndReason::SessionGoneAtRestore,
                );
                if let Some(binding) = engram_root_journal(
                    &inner.engram_named_root_journal,
                    &root.store,
                    &root.claim_id,
                )
                .and_then(|journal| journal.read_binding.clone())
                    && let Some(history) = inner.engram_work_naming_history.find_mut(|history| {
                        history.store == root.store && history.work_id == root.work_id
                    })
                {
                    history.retain_recovery_run(&binding);
                }
            }
        }
        engram_end_orphaned_work_source_roots(&mut inner.engram_work_source_roots, |named_by| {
            session_ids.contains(named_by)
        });
        // Pending host lines are not persisted; a settlement none carried yet is.
        AppState::present_undelivered_settlements_at_load(&mut inner);
        *inner
            .session_id_index
            .lock()
            .expect("session id index poisoned") = SessionIdIndex::from_sessions(&inner.sessions);
        *inner
            .published_session_waits
            .lock()
            .expect("published session waits mutex poisoned") =
            PublishedSessionWaits::from_state_inner(&inner);
        Ok(inner)
    }
}

fn engram_source_root_generation_is_unset(value: &u64) -> bool {
    *value == 0
}

pub(crate) fn session_flag_is_false(value: &bool) -> bool {
    !*value
}

// Load-only recognition of old queue metadata. These bytes are history, never
// an admission owner or permission to execute the stored control request.
fn stored_queue_has_control_history(queued: &QueuedPromptRecord) -> Result<bool> {
    let raw = serde_json::to_value(queued)?;
    Ok(raw.get("engram_bind").is_some_and(|value| !value.is_null())
        || raw
            .get("engram_evaluate")
            .is_some_and(|value| !value.is_null())
        || raw["engram_waiting"] == true
        || raw["engram_interrupted"] == true)
}

/// Returns whether the same Codex notice identity applies.
pub(crate) fn same_codex_notice_identity(left: &CodexNotice, right: &CodexNotice) -> bool {
    left.kind == right.kind
        && left.level == right.level
        && left.title == right.title
        && left.detail == right.detail
        && left.code == right.code
}

/// Represents a persisted session record.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PersistedSessionRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) restart_recovery: Option<SessionRestartRecovery>,
    // Only the writer that committed this captured row may acknowledge it.
    // The stamp and its incarnation are never stored or restored as proof.
    #[serde(skip)]
    pub(crate) source_stamp: Option<PersistSessionWriteStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) federation_mailbox_binding: Option<FederationMailboxBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) federation_automatic_mailbox_binding: Option<FederationMailboxBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) federation_retired_automatic_mailbox_bindings: Vec<FederationMailboxBinding>,
    #[serde(default = "new_federation_native_creation_id")]
    pub(crate) federation_native_creation_id: String,
    pub(crate) active_codex_approval_policy: Option<CodexApprovalPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) active_codex_reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) active_codex_sandbox_mode: Option<CodexSandboxMode>,
    pub(crate) codex_approval_policy: CodexApprovalPolicy,
    pub(crate) codex_reasoning_effort: CodexReasoningEffort,
    pub(crate) codex_sandbox_mode: CodexSandboxMode,
    /// Absent from records written before app-server profiles existed; such
    /// a thread lives in the default Codex home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_thread_profile: Option<SharedCodexProfile>,
    /// The Codex account generation the thread was saved under; absent from
    /// records written before account generations existed (generation 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_thread_account_generation: Option<u64>,
    pub(crate) external_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gemini_conversation: Option<GeminiConversationState>,
    #[serde(skip)]
    pub(crate) captured_gemini_generation: u64,
    #[serde(skip)]
    pub(crate) loaded_from_sqlite: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_terminal_archive: Option<CodexTerminalArchive>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(crate) queued_prompts: VecDeque<QueuedPromptRecord>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) cancelled_typed_mailbox_messages: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub(crate) queued_peer_messages: HashMap<String, Vec<PendingPrompt>>,
    /// Written so a content fence can prove the exact held entry is durable.
    /// Read back, an entry's content is durable, so loading clears them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) queued_prompt_durability_holds: BTreeMap<String, QueuedPromptDurabilityHold>,
    /// Delivery receipts. Written so a write-ahead fence can prove a hand-off
    /// record durable; loading settles a hand-off without acceptance as
    /// ambiguous (`prompt_delivery.rs`).
    #[serde(default, skip_serializing_if = "DeliveryReceipts::is_empty")]
    pub(crate) prompt_deliveries: DeliveryReceipts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) human_queue_choices: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) orchestrator_auto_dispatch_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queue_pause_reason: Option<QueuePauseReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_capacity_retry: Option<ProviderCapacityRetry>,
    /// Original keys of removed control-only fields, retained without live
    /// tokens, grants, retry schedules or recovery owners.
    #[serde(flatten)]
    pub(crate) historical_control: BTreeMap<String, Value>,
    /// One marker per background full gate carried when the record was
    /// written (`engram/turn_checks/carried.rs`). A host restart loses the carried
    /// checks themselves; loading tells each holder its run lost its credit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_carried_launches: Vec<EngramCarriedLaunchMarker>,
    /// An operator queue pause (`EngramSessionState::operator_paused`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    engram_operator_paused: bool,
    /// Ordinary captured-observation deletion custody, independent of control history.
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) engram_observation_delete_requested: bool,
    /// Immutable observation history survives a host restart; no grant is restored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram_runtime_checkpoint: Option<EngramRuntimeCheckpointBasis>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) engram_named_root_continuations: BTreeMap<String, EngramNamedRootContinuation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_settled_named_root_continuations: Vec<EngramNamedRootSettledKey>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) engram_non_requeueable_named_root_receipts: BTreeSet<String>,
    /// Optional comparison data; older readers may omit it conservatively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram_evaluation_checkpoint: Option<EngramEvaluationCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram_unadmitted_active_turn: Option<EngramRuntimeObservedTurn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_unadmitted_closing_jobs: Vec<EngramRuntimeClosingJob>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) engram_unadmitted_reports: Vec<EngramRuntimeObservationReport>,
    /// The queue head a user Stop held (`EngramSessionState::stopped_prompt_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    engram_stopped_prompt_id: Option<String>,
    #[serde(skip)]
    pub(crate) message_start_index: usize,
    /// Runtime-only instruction for the SQLite serializer. Full snapshots set
    /// it; delta snapshots clear it unless the independent history stamp moved.
    #[serde(skip)]
    pub(crate) persist_prompt_history: bool,
    #[serde(serialize_with = "serialize_persisted_session_view")]
    pub(crate) session: Session,
}

// Legacy/full JSON exports retain the same persisted projection. Normalized
// SQLite metadata has no bodies here; its selected rows project separately.
fn serialize_persisted_session_view<S: serde::Serializer>(
    session: &Session,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let mut projected = session.clone();
    // Provider observations are process-local, not a durable receipt ledger.
    projected.provider_handoffs.clear();
    projected.provider_handoff_history = None;
    for index in 0..projected.messages.len() {
        if matches!(projected.messages.get(index), Some(Message::EngramControl { card, .. })
            if card.causal_failure.as_ref().is_some_and(|cause| cause.publication_pending))
        {
            if let Message::EngramControl { card, .. } = &mut projected.messages[index]
                && let Some(cause) = &mut card.causal_failure
            {
                cause.publication_pending = false;
            }
        }
    }
    projected.serialize(serializer)
}

pub(crate) fn validate_remote_proxy_identity<'a>(
    remote_id: Option<&'a str>,
    remote_session_id: Option<&'a str>,
) -> Result<Option<(&'a str, &'a str)>> {
    match (remote_id, remote_session_id) {
        (None, None) => Ok(None),
        (Some(remote_id), Some(_)) if remote_id.trim().is_empty() => {
            bail!("remoteId must not be empty")
        }
        (Some(_), Some(remote_session_id)) if remote_session_id.trim().is_empty() => {
            bail!("remoteSessionId must not be empty")
        }
        (Some(remote_id), Some(remote_session_id)) => Ok(Some((remote_id, remote_session_id))),
        (Some(_), None) => bail!("remoteId requires remoteSessionId"),
        (None, Some(_)) => bail!("remoteSessionId requires remoteId"),
    }
}

/// Enforces the same bounded prompt-history input policy used by live sessions.
/// Optional settings retain their stored value; their consumers own defaults.
pub(crate) fn normalize_persisted_session_prompt_history(session: &mut Session) {
    session.prompt_history = normalize_prompt_history(std::mem::take(&mut session.prompt_history));
}

impl PersistedSessionRecord {
    const CHECKPOINT_KEY: &str = "engramCheckpointOperation";

    fn checkpoint_mirror(&self) -> Option<&Value> {
        self.historical_control.get(Self::CHECKPOINT_KEY)
    }

    pub(super) fn may_have_sqlite_checkpoint_mirror(&self) -> bool {
        use std::ops::Bound::{Included, Unbounded};

        // SQLite can end an escaped label at NUL. In BTreeMap order the
        // exact key and all its NUL extensions come before any other suffix.
        self.historical_control
            .range::<str, _>((Included(Self::CHECKPOINT_KEY), Unbounded))
            .next()
            .and_then(|(key, _)| key.strip_prefix(Self::CHECKPOINT_KEY))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('\0'))
    }

    pub(crate) fn mailbox_binding(&self) -> Option<&FederationMailboxBinding> {
        self.federation_mailbox_binding
            .as_ref()
            .or(self.federation_automatic_mailbox_binding.as_ref())
    }

    pub(crate) fn clone_without_messages(&self) -> Self {
        Self {
            source_stamp: self.source_stamp.clone(),
            restart_recovery: self.restart_recovery.clone(),
            federation_mailbox_binding: self.federation_mailbox_binding.clone(),
            federation_automatic_mailbox_binding: self.federation_automatic_mailbox_binding.clone(),
            federation_retired_automatic_mailbox_bindings: self
                .federation_retired_automatic_mailbox_bindings
                .clone(),
            federation_native_creation_id: self.federation_native_creation_id.clone(),
            active_codex_approval_policy: self.active_codex_approval_policy.clone(),
            active_codex_reasoning_effort: self.active_codex_reasoning_effort.clone(),
            active_codex_sandbox_mode: self.active_codex_sandbox_mode.clone(),
            codex_approval_policy: self.codex_approval_policy.clone(),
            codex_reasoning_effort: self.codex_reasoning_effort.clone(),
            codex_sandbox_mode: self.codex_sandbox_mode.clone(),
            codex_thread_profile: self.codex_thread_profile.clone(),
            codex_thread_account_generation: self.codex_thread_account_generation,
            external_session_id: self.external_session_id.clone(),
            gemini_conversation: self.gemini_conversation.clone(),
            captured_gemini_generation: self.captured_gemini_generation,
            loaded_from_sqlite: self.loaded_from_sqlite,
            codex_terminal_archive: self.codex_terminal_archive.clone(),
            queued_prompts: self.queued_prompts.clone(),
            cancelled_typed_mailbox_messages: self.cancelled_typed_mailbox_messages.clone(),
            queued_peer_messages: self.queued_peer_messages.clone(),
            queued_prompt_durability_holds: self.queued_prompt_durability_holds.clone(),
            prompt_deliveries: self.prompt_deliveries.clone(),
            human_queue_choices: self.human_queue_choices.clone(),
            remote_id: self.remote_id.clone(),
            remote_session_id: self.remote_session_id.clone(),
            orchestrator_auto_dispatch_blocked: self.orchestrator_auto_dispatch_blocked.clone(),
            queue_pause_reason: self.queue_pause_reason.clone(),
            provider_capacity_retry: self.provider_capacity_retry.clone(),
            historical_control: self.historical_control.clone(),
            engram_carried_launches: self.engram_carried_launches.clone(),
            engram_operator_paused: self.engram_operator_paused.clone(),
            engram_observation_delete_requested: self.engram_observation_delete_requested,
            engram_runtime_checkpoint: self.engram_runtime_checkpoint.clone(),
            engram_named_root_continuations: self.engram_named_root_continuations.clone(),
            engram_settled_named_root_continuations: self
                .engram_settled_named_root_continuations
                .clone(),
            engram_non_requeueable_named_root_receipts: self
                .engram_non_requeueable_named_root_receipts
                .clone(),
            engram_evaluation_checkpoint: self.engram_evaluation_checkpoint.clone(),
            engram_unadmitted_active_turn: self.engram_unadmitted_active_turn.clone(),
            engram_unadmitted_closing_jobs: self.engram_unadmitted_closing_jobs.clone(),
            engram_unadmitted_reports: self.engram_unadmitted_reports.clone(),
            engram_stopped_prompt_id: self.engram_stopped_prompt_id.clone(),
            message_start_index: self.message_start_index.clone(),
            persist_prompt_history: self.persist_prompt_history.clone(),
            session: self.session.clone_without_messages(),
        }
    }

    /// Builds the value from record.
    pub(crate) fn from_record(record: &SessionRecord) -> Self {
        Self::from_record_with_closing_jobs(record, engram_retained_closing_jobs(&record.engram))
    }

    /// Builds the value from record using a pre-compacted closing-job vector so
    /// callers that already ran retention in the same snapshot do not rescan.
    pub(crate) fn from_record_with_closing_jobs(
        record: &SessionRecord,
        engram_unadmitted_closing_jobs: Vec<EngramRuntimeClosingJob>,
    ) -> Self {
        let mut session = record.session.clone();
        if record.is_local_session() {
            session.pending_prompts.clear();
        }
        session.live_activity = None;
        session.session_mutation_stamp = None;

        Self {
            source_stamp: Some(PersistSessionWriteStamp::capture(record)),
            restart_recovery: record.restart_recovery.clone(),
            active_codex_approval_policy: record.active_codex_approval_policy,
            federation_mailbox_binding: record.federation_mailbox_binding.clone(),
            federation_automatic_mailbox_binding: record
                .federation_automatic_mailbox_binding
                .clone(),
            federation_retired_automatic_mailbox_bindings: record
                .federation_retired_automatic_mailbox_bindings
                .clone(),
            federation_native_creation_id: record.federation_native_creation_id.clone(),
            active_codex_reasoning_effort: record.active_codex_reasoning_effort,
            active_codex_sandbox_mode: record.active_codex_sandbox_mode,
            codex_approval_policy: record.codex_approval_policy,
            codex_reasoning_effort: record.codex_reasoning_effort,
            codex_sandbox_mode: record.codex_sandbox_mode,
            codex_thread_profile: record.codex_thread_profile,
            codex_thread_account_generation: record.codex_thread_account_generation,
            external_session_id: record.external_session_id.clone(),
            gemini_conversation: record
                .gemini_conversation
                .as_ref()
                .filter(|state| record.external_session_id.as_deref() == Some(&state.external_id))
                .cloned(),
            captured_gemini_generation: record.gemini_conversation_generation,
            loaded_from_sqlite: false,
            codex_terminal_archive: record.codex_terminal_archive.clone(),
            queued_prompts: record.queued_prompts.clone(),
            cancelled_typed_mailbox_messages: record.cancelled_typed_mailbox_messages.clone(),
            queued_peer_messages: record.queued_peer_messages.clone(),
            queued_prompt_durability_holds: record.queued_prompt_durability_holds.clone(),
            prompt_deliveries: record.prompt_deliveries.clone(),
            human_queue_choices: record.human_queue_choices.clone(),
            remote_id: record.remote_id.clone(),
            remote_session_id: record.remote_session_id.clone(),
            orchestrator_auto_dispatch_blocked: record.orchestrator_auto_dispatch_blocked,
            queue_pause_reason: record
                .orchestrator_auto_dispatch_blocked
                .then(|| record.queue_pause_reason.clone())
                .flatten(),
            provider_capacity_retry: record.provider_capacity_retry.clone(),
            historical_control: record.engram.historical_control.clone(),
            engram_carried_launches: record
                .engram
                .carried_checks
                .iter()
                .map(EngramCarriedCheck::marker)
                .collect(),
            engram_runtime_checkpoint: record.engram.runtime_checkpoint.clone(),
            engram_named_root_continuations: record.engram.named_root_continuations.clone(),
            engram_settled_named_root_continuations: record
                .engram
                .settled_named_root_continuations
                .clone(),
            engram_non_requeueable_named_root_receipts: record
                .engram
                .non_requeueable_named_root_receipts
                .clone(),
            engram_evaluation_checkpoint: record.engram.evaluation_checkpoint.clone(),
            engram_unadmitted_active_turn: record.engram.unadmitted_active_turn.clone(),
            engram_unadmitted_closing_jobs,
            engram_unadmitted_reports: record.engram.unadmitted_reports.clone(),
            engram_stopped_prompt_id: record.engram.stopped_prompt_id.clone(),
            engram_operator_paused: record.engram.operator_paused,
            engram_observation_delete_requested: record.engram.observation_delete_requested,
            message_start_index: record.message_start_index,
            persist_prompt_history: true,
            session,
        }
    }

    /// Converts the value into record.
    pub(crate) fn into_record(self) -> Result<SessionRecord> {
        if self.federation_mailbox_binding.is_some()
            && self.federation_automatic_mailbox_binding.is_some()
        {
            return Err(anyhow!(
                "persisted session has both explicit and automatic mailbox authority"
            ));
        }
        if let Some(binding) = self.mailbox_binding() {
            binding
                .validate()
                .map_err(|_| anyhow!("invalid persisted mailbox binding"))?;
            if binding.identity.session_id != self.session.id {
                return Err(anyhow!(
                    "persisted mailbox binding has another native session"
                ));
            }
        }
        let mut retired = HashSet::new();
        for binding in &self.federation_retired_automatic_mailbox_bindings {
            binding
                .validate()
                .map_err(|_| anyhow!("invalid retired automatic mailbox route"))?;
            if binding.identity.session_id != self.session.id
                || self.mailbox_binding() == Some(binding)
                || !retired.insert(binding.participant_key())
            {
                return Err(anyhow!("invalid retired automatic mailbox route ownership"));
            }
        }
        let remote_proxy_identity = validate_remote_proxy_identity(
            self.remote_id.as_deref(),
            self.remote_session_id.as_deref(),
        )
        .with_context(|| {
            format!(
                "persisted session `{}` has invalid remote proxy identity",
                self.session.id
            )
        })?;
        let mut session = self.session;
        session.role = session
            .role
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        session.provider_handoffs.clear();
        session.provider_handoff_history = None;
        normalize_persisted_session_prompt_history(&mut session);
        validate_persisted_session_fields(&session, self.external_session_id.as_deref())?;
        session.session_mutation_stamp = None;
        session.external_session_id = self.external_session_id.clone();
        session.live_activity = None;
        // A saved settings-change preview carries no live reset fence.
        if session
            .preview
            .starts_with("Waiting: Engram project settings are changing")
        {
            session.preview = "Ready for a prompt.".to_owned();
        }
        if session.agent.acp_runtime().is_none() {
            session.model_options.clear();
            session.opencode_effort_options.clear();
            session.opencode_current_effort = None;
            session.opencode_mode_options.clear();
            session.opencode_current_mode = None;
        }
        if remote_proxy_identity.is_none() {
            session.pending_prompts.clear();
            if session.agent == Agent::Gemini {
                session.model_options.clear();
                session.gemini_reasoning.clear_observation();
            }
        } else {
            // Cached proxies only carry the owner's list classification.
            // Discard a stale native link without changing the transcript.
            session.parent_delegation_id = None;
        }

        let mut historical_control_hold = [
            "engramAbortRetry",
            "engramBindRetry",
            "engramAdmissionRetry",
            "engramBeginPreparationLineage",
            "engramSourceObservationGate",
        ]
        .iter()
        .any(|key| {
            self.historical_control
                .get(*key)
                .is_some_and(|value| !value.is_null())
        });
        for queued in &self.queued_prompts {
            historical_control_hold |= stored_queue_has_control_history(queued)?;
        }
        // A historical operation is not the owner of an ordinary pause.
        // Only these exact retired presentation cuts identify the last pause
        // writer. Errors, active/unknown runtimes, operator/resource holds and
        // unproven older pauses remain held until ordinary explicit Resume.
        // This is load-only migration evidence, never a live dispatch policy.
        let retired_pause_owned = historical_control_hold
            && session.status == SessionStatus::Idle
            && !self.engram_operator_paused
            && self.engram_stopped_prompt_id.is_none()
            && self.provider_capacity_retry.is_none()
            && !self.prompt_deliveries.values().any(|delivery| {
                matches!(
                    delivery.disposition,
                    PromptDeliveryDisposition::HandingOff | PromptDeliveryDisposition::Ambiguous
                )
            })
            && matches!(
                session.preview.as_str(),
                "Engram recovered authorization retained. Resume to recover the exact queued prompt."
                    | "Engram control is off; recovered authorization retained. Cancel the queued prompt before continuing."
                    | "Engram settings changed. Authorization retained; cancel or reconcile before continuing."
            );
        let ordinary_paused = self.orchestrator_auto_dispatch_blocked && !retired_pause_owned;

        // Read back from the durable row, every held entry's content is
        // durable: each hold loads acknowledged, so it holds nothing back and
        // only keeps its still-queued entry standalone.
        let queued_prompt_durability_holds = self
            .queued_prompt_durability_holds
            .into_iter()
            .filter(|(prompt_id, _)| {
                self.queued_prompts
                    .iter()
                    .any(|queued| queued.pending_prompt.id == *prompt_id)
            })
            .map(|(prompt_id, mut hold)| {
                hold.acknowledged = true;
                hold.failure = None;
                (prompt_id, hold)
            })
            .collect();
        let mut record = SessionRecord {
            restart_recovery: self.restart_recovery,
            federation_mailbox_binding: self.federation_mailbox_binding,
            federation_automatic_mailbox_binding: self.federation_automatic_mailbox_binding,
            federation_retired_automatic_mailbox_bindings: self
                .federation_retired_automatic_mailbox_bindings,
            federation_native_creation_id: self.federation_native_creation_id,
            mirrored_mailbox_participant_id: None,
            session_role_notice: SessionRoleNoticeState::default(),
            codex_delegation_release: None,
            codex_terminal_archive: self.codex_terminal_archive,
            active_codex_approval_policy: self.active_codex_approval_policy,
            active_codex_reasoning_effort: self.active_codex_reasoning_effort,
            active_codex_sandbox_mode: self.active_codex_sandbox_mode,
            active_turn_generation: 0,
            human_prompt_turn: None,
            mailbox_continuations: MailboxContinuationCoverage::default(),
            active_turn_mailbox_notification: None,
            active_turn_start_message_count: None,
            file_change_tracking: None,
            active_turn_file_changes: BTreeMap::new(),
            active_turn_file_change_grace_deadline: None,
            unmediated_claude_turn: None,
            adopted_claude_turn_generation: None,
            claude_outstanding: ClaudeOutstandingWork::default(),
            pending_launcher_outputs: Default::default(),
            unassigned_claude_observations: VecDeque::new(),
            agent_commands: Vec::new(),
            codex_approval_policy: self.codex_approval_policy,
            codex_reasoning_effort: self.codex_reasoning_effort,
            codex_sandbox_mode: self.codex_sandbox_mode,
            codex_thread_profile: self.codex_thread_profile,
            codex_thread_account_generation: self.codex_thread_account_generation,
            external_session_id: self.external_session_id.clone(),
            gemini_conversation: self.gemini_conversation.clone(),
            gemini_conversation_generation: 0,
            durable_gemini_conversation: self.loaded_from_sqlite.then(|| {
                let conversation = self
                    .gemini_conversation
                    .as_ref()
                    .filter(|state| self.external_session_id.as_deref() == Some(&state.external_id))
                    .cloned();
                DurableGeminiConversation {
                    external_session_id: self.external_session_id,
                    conversation,
                    generation: 0,
                }
            }),
            gemini_override_reservation: None,
            pending_claude_approvals: HashMap::new(),
            pending_claude_user_inputs: HashMap::new(),
            pending_codex_approvals: HashMap::new(),
            pending_codex_user_inputs: HashMap::new(),
            pending_codex_mcp_elicitations: HashMap::new(),
            pending_codex_app_requests: HashMap::new(),
            pending_acp_approvals: HashMap::new(),
            pending_acp_approval_order: VecDeque::new(),
            queued_prompts: self.queued_prompts,
            cancelled_typed_mailbox_messages: self.cancelled_typed_mailbox_messages,
            queued_peer_messages: self.queued_peer_messages,
            queued_prompt_durability_holds,
            last_delivery_sequence: self
                .prompt_deliveries
                .values()
                .map(|d| d.sequence)
                .max()
                .unwrap_or_default(),
            live_prompt_attempts: Default::default(),
            wait_prompt_ids: crate::prompt_queue::wait_delivery::WaitIndex::from_receipts(
                &self.prompt_deliveries,
            ),
            prompt_deliveries: self.prompt_deliveries,
            human_queue_choices: self.human_queue_choices,
            provider_handoff_observations: ProviderHandoffObservations::default(),
            message_start_index: self.message_start_index,
            message_positions: build_message_positions(&session.messages),
            remote_id: self.remote_id,
            remote_session_id: self.remote_session_id,
            runtime: SessionRuntime::None,
            project_environment: AppliedProjectEnvironment::default(),
            engram_mcp_installed: None,
            runtime_reset_required: false,
            codex_mcp_config_refresh_pending: false,
            #[cfg(windows)]
            retained_dedicated_owners: Vec::new(),
            engram_mcp_runtime_quarantined: false,
            orchestrator_auto_dispatch_blocked: ordinary_paused,
            queue_pause_reason: if ordinary_paused {
                self.queue_pause_reason
            } else {
                None
            },
            turn_failure_kind: None,
            provider_capacity_retry: self.provider_capacity_retry,
            codex_terminal_identity_unresolved: false,
            engram: EngramSessionState {
                historical_control: self.historical_control,
                runtime_checkpoint: self.engram_runtime_checkpoint,
                named_root_continuations: self.engram_named_root_continuations,
                settled_named_root_continuations: self.engram_settled_named_root_continuations,
                non_requeueable_named_root_receipts: self
                    .engram_non_requeueable_named_root_receipts,
                evaluation_checkpoint: self.engram_evaluation_checkpoint,
                unadmitted_active_turn: self.engram_unadmitted_active_turn,
                unadmitted_closing_jobs: self.engram_unadmitted_closing_jobs,
                unadmitted_reports: self.engram_unadmitted_reports,
                stopped_prompt_id: self.engram_stopped_prompt_id.clone(),
                operator_paused: self.engram_operator_paused,
                observation_delete_requested: self.engram_observation_delete_requested,
                ..EngramSessionState::default()
            },
            runtime_stop_in_progress: false,
            runtime_stop_owner: None,
            runtime_stop_generation: 0,
            auto_dispatch_pause_epoch: 0,
            operator_stop_generation: 0,
            engram_mcp_revocation_pending: false,
            deferred_stop_callbacks: Vec::new(),
            in_flight_boot_workflow_retries: HashMap::new(),
            boot_leading_mailbox_retry: crate::turn::BootLeadingMailboxRetryState::Unused,
            orphan_error_recovery_eligible: matches!(
                session.status,
                SessionStatus::Error
                    | SessionStatus::Active
                    | SessionStatus::Approval
                    | SessionStatus::Stopping
            ),
            active_wait_carrier_dedicated_reset: None,
            hidden: false,
            // Start unstamped. `into_inner` stamps one-time durable load
            // repairs after it has constructed the shared stamp owner.
            body_sequence: SessionBodySequence::default(),
            mutation_stamp: 0,
            persist_incarnation: Arc::new(()),
            prompt_history_mutation_stamp: 0,
            session,
        };
        // The persisted record flag is the authority; the wire projection
        // is rebuilt from it so a loaded session never advertises a stale
        // paused/unpaused state from an older snapshot.
        record.session.queue_paused = record.orchestrator_auto_dispatch_blocked;
        restore_codex_terminal_archive_barrier(&mut record);
        // A restarted host cannot prove that an in-flight Resume sent nothing.
        // Keep the persisted hold and leave recovery to the operator.
        clear_provider_capacity_retry(&mut record);
        // A hand-off without acceptance is ambiguous after a restart, and its
        // entry never runs again; this happens before any recovery below
        // reads the queue head.
        settle_prompt_deliveries_after_load(&mut record);
        for queued in &mut record.queued_prompts {
            if queued.promoted_message_index.is_some() {
                queued.promotion_disposition_known = true;
            } else if !queued.promotion_disposition_known {
                queued.promoted_message_index = record
                    .message_positions
                    .get(&queued.pending_prompt.id)
                    .map(|index| record.message_start_index + index);
                if queued.promoted_message_index.is_some() || record.message_start_index == 0 {
                    queued.promotion_disposition_known = true;
                } else {
                    // Missing evicted transcript evidence proves no delivery
                    // disposition. Preserve the head as an ordinary unknown
                    // hand-off; never replay it as a new user operation.
                    queued.engram_ordinary_handoff = true;
                }
            }
        }
        // A background full gate carried when the host went down lost its
        // credit: the host could not watch its worktree meanwhile.
        for marker in &self.engram_carried_launches {
            let line = EngramHost::carried_lost_to_restart_line(marker);
            eprintln!("engram> session={} {line}", record.session.id);
            record.engram.set_pending_source_root_line(line);
        }
        // A carried launch's members lost their artifact observation across
        // restart. Historical owed-bind entries stay in historical_control;
        // loading never decides, retries or sends them.
        let unbound = self
            .engram_carried_launches
            .iter()
            .flat_map(|marker| {
                marker.bind_members.iter().map(|member| {
                    engram_batch_member_lost_line(member, "before the batch gate settled")
                })
            })
            .collect::<Vec<_>>();
        for line in unbound {
            eprintln!("engram> session={} {line}", record.session.id);
            record.engram.set_pending_source_root_line(line);
        }
        // Queue hand-off ambiguity is settled above by the ordinary delivery
        // owner. Historical control images never replace that settled queue
        // or rebuild a token, grant, retry or admission barrier.
        sync_codex_thread_state(&mut record);
        sync_pending_prompts(&mut record);
        record
            .session
            .prompt_deliveries
            .reset_capacity_holds_after_load();
        Ok(record)
    }
}

/// Validates persisted session fields.
pub(crate) fn validate_persisted_session_fields(
    session: &Session,
    external_session_id: Option<&str>,
) -> Result<()> {
    if session.external_session_id.as_deref() != external_session_id {
        return Err(anyhow!(
            "persisted session `{}` has mismatched externalSessionId",
            session.id
        ));
    }

    if session.agent.supports_cursor_mode() {
        if session.cursor_mode.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing cursorMode",
                session.id
            ));
        }
    } else if session.cursor_mode.is_some() {
        return Err(anyhow!(
            "persisted session `{}` should not define cursorMode for {} sessions",
            session.id,
            session.agent.name()
        ));
    }

    if session.agent.supports_claude_approval_mode() {
        if session.claude_approval_mode.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing claudeApprovalMode",
                session.id
            ));
        }
        if session.claude_effort.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing claudeEffort",
                session.id
            ));
        }
    } else if session.claude_approval_mode.is_some() || session.claude_effort.is_some() {
        return Err(anyhow!(
            "persisted session `{}` should not define Claude settings for {} sessions",
            session.id,
            session.agent.name()
        ));
    }

    if session.agent.supports_gemini_approval_mode() {
        if session.gemini_approval_mode.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing geminiApprovalMode",
                session.id
            ));
        }
    } else if session.gemini_approval_mode.is_some() {
        return Err(anyhow!(
            "persisted session `{}` should not define geminiApprovalMode for {} sessions",
            session.id,
            session.agent.name()
        ));
    }

    if !session.agent.supports_opencode_settings() && session.opencode_approval_mode.is_some() {
        return Err(anyhow!(
            "opencodeApprovalMode is only valid for OpenCode sessions"
        ));
    }

    // Legacy Kimi records have no policy or mode and read as ask/default.
    if session.agent != Agent::Kimi
        && (session.kimi_approval_mode.is_some()
            || session.kimi_mode.is_some()
            || session.kimi_current_mode.is_some())
    {
        return Err(anyhow!(
            "kimiApprovalMode, kimiMode and kimiCurrentMode are only valid for Kimi sessions"
        ));
    }

    if session.agent.supports_codex_prompt_settings() {
        if session.approval_policy.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing approvalPolicy",
                session.id
            ));
        }
        if session.reasoning_effort.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing reasoningEffort",
                session.id
            ));
        }
        if session.sandbox_mode.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing sandboxMode",
                session.id
            ));
        }
    } else if session.approval_policy.is_some()
        || session.reasoning_effort.is_some()
        || session.sandbox_mode.is_some()
    {
        return Err(anyhow!(
            "persisted session `{}` should not define Codex prompt settings for {} sessions",
            session.id,
            session.agent.name()
        ));
    }

    let expects_codex_thread_state =
        session.agent.supports_codex_prompt_settings() && external_session_id.is_some();
    if expects_codex_thread_state {
        if session.codex_thread_state.is_none() {
            return Err(anyhow!(
                "persisted session `{}` is missing codexThreadState",
                session.id
            ));
        }
    } else if session.codex_thread_state.is_some() {
        return Err(anyhow!(
            "persisted session `{}` should not define codexThreadState without an active Codex thread",
            session.id
        ));
    }

    if session.agent.supports_opencode_settings() {
        let model = session
            .opencode_model
            .as_deref()
            .ok_or_else(|| {
                anyhow!(
                    "persisted session `{}` is missing opencodeModel",
                    session.id
                )
            })
            .and_then(normalize_opencode_model)?;
        let mode = session
            .opencode_mode
            .as_deref()
            .ok_or_else(|| anyhow!("persisted session `{}` is missing opencodeMode", session.id))
            .and_then(normalize_opencode_mode)?;
        let effort = session
            .opencode_effort
            .as_deref()
            .map(normalize_opencode_effort)
            .transpose()?;
        let effective_model = normalize_opencode_model(&session.model)?;
        let current_effort = session
            .opencode_current_effort
            .as_deref()
            .map(normalize_opencode_effort)
            .transpose()?;
        let current_mode = session
            .opencode_current_mode
            .as_deref()
            .map(normalize_opencode_mode)
            .transpose()?;
        if model != session.opencode_model.as_deref().unwrap_or_default()
            || effort.as_deref() != session.opencode_effort.as_deref()
            || mode != session.opencode_mode.as_deref().unwrap_or_default()
            || effective_model != session.model
            || current_effort.as_deref() != session.opencode_current_effort.as_deref()
            || current_mode.as_deref() != session.opencode_current_mode.as_deref()
        {
            return Err(anyhow!(
                "persisted session `{}` has unnormalized OpenCode settings",
                session.id
            ));
        }
    } else if session.opencode_model.is_some()
        || session.opencode_effort.is_some()
        || session.opencode_current_effort.is_some()
        || !session.opencode_effort_options.is_empty()
        || session.opencode_mode.is_some()
        || session.opencode_current_mode.is_some()
        || !session.opencode_mode_options.is_empty()
    {
        return Err(anyhow!(
            "persisted session `{}` should not define OpenCode settings for {} sessions",
            session.id,
            session.agent.name()
        ));
    }

    Ok(())
}
