// Owns canonical naming history and the durable publication boundary for one
// work in one authority store. Protocol callers submit facts; captures and
// evaluations consume only acknowledged authority. Uses the existing writer.

use crate::engram::host_adapter::{
    ENGRAM_MIN_CALL_TIMEOUT, EngramAuthorityStoreKey, EngramBindingTarget, EngramConnectionConfig,
    EngramControlRequest, EngramControlWorkBinding, EngramProjectSettings, EngramTransportError,
    parse_engram_result,
};
#[cfg(test)]
use crate::engram::named_root::binding::TEST_ENGRAM_DURING_ROOT_LIFECYCLE_READ;
use crate::engram::named_root::binding::{
    EngramNamedRootJournal, EngramNamedRootKind, EngramNamedRootReadPosition,
    EngramNamedRootReadResponse, EngramNamedRootReceipt, EngramNamedRootState,
    EngramRootReconciliation, EngramRootRetirement, EngramWorkNamingHistory,
    engram_named_at_matches, engram_root_journal,
};
use crate::engram::named_root::capacity::{
    engram_named_root_read_refusal_closes_claim, engram_named_root_record_refused_claim_locked,
    engram_named_root_session_present, engram_root_claim_retirement_reason,
};
use crate::engram::named_root::capture_reason::EngramUnconfirmedRootReason;
use crate::engram::named_root::journal::engram_compact_root_journal;
#[cfg(test)]
use crate::engram::named_root::reclamation::engram_root_reclamation_planning_boundary;
use crate::engram::named_root::reclamation::{
    EngramReclamationSession, EngramRootReaderSnapshot, EngramRootReclamationRoute,
    engram_named_root_current_binding, engram_named_root_current_owner,
    engram_publish_root_retirements_locked, engram_retire_exact_root_locked,
    engram_root_reclamation_emit, engram_root_reclamation_route_current,
    engram_root_retirement_reason,
};
use crate::engram::named_root::release::engram_named_root_claim_holder;
use crate::engram::named_root::retained_runs::{
    ENGRAM_STORE_INTEGRITY_ALARM, EngramNamedRootReadRefusal, EngramRetainedRunConsole,
    engram_named_root_read_refusal, engram_recovery_run_held_locked,
    engram_refused_run_journals_settle_locked, engram_run_retired,
    engram_settle_refused_run_journals_locked, engram_settle_reopened_retired_journals_locked,
    engram_transport_error_shows_store_damage,
};
use crate::engram::source::{
    EngramSourceRootNoticeKind, EngramWorkSourceRoot, engram_work_source_root_for_claim,
    engram_work_source_root_for_work,
};
use crate::persist::PersistedState;
use crate::persist::{PersistFence, PersistFenceError, PersistFenceTarget};
#[cfg(test)]
use crate::persist::{
    PersistMetadataSnapshotStale, SqlitePersistConnectionCache,
    open_sqlite_state_connection_unconfigured, persist_delta_via_cache,
};
use crate::session::RuntimeToken;
#[cfg(test)]
use crate::state::collect_persist_delta_from_shared_state;
use crate::state::{
    AppState, PersistRequest, RuntimeStopOwnerKind, SessionRecord, StateInner, StateMutexGuard,
};
use crate::wire::ApiError;
#[cfg(test)]
use anyhow::Context;
use anyhow::Result;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(test)]
use std::collections::HashMap;
use std::collections::{BTreeSet, HashSet};
#[cfg(test)]
use std::path::{Path as FsPath, PathBuf};
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub(crate) const ENGRAM_NAMING_HISTORY_EPOCH: u64 = 1;

/// The outcome of this exact recovery, independent of other retained runs.
/// Only an accepted read can supply a fence for superseding cached bindings.
#[derive(Debug)]
pub(crate) enum EngramSelectionRead {
    NotRead,
    Confirmed { claim_fence: Option<i64> },
    Failed(String),
}

/// The refusal when another owner replaced a work's authority image before
/// this one was acknowledged. A caller may prepare a fresh image and try
/// again when what it acts on is unchanged.
pub(crate) const ENGRAM_AUTHORITY_IMAGE_SUPERSEDED_ERROR: &str =
    "named-root acknowledgement belongs to a superseded authority image";
const ENGRAM_AUTHORITY_RESPONSE_SUPERSEDED_ERROR: &str =
    "named-root response belongs to a superseded work owner";

/// How many times a naming prepares a fresh authority image after another
/// owner superseded the previous one, within the naming's own budget.
pub(crate) const ENGRAM_NAMING_SUPERSEDED_RETRIES: usize = 3;

/// Local facts a naming read is allowed to confirm. Kept names capture these
/// before dropping the state lock, so recovery cannot adopt a rival selection.
pub(crate) struct EngramNamingReadContext {
    pub(crate) selection: Option<EngramWorkSourceRoot>,
    pub(crate) journal: Option<EngramNamedRootJournal>,
}

impl EngramNamingReadContext {
    pub(crate) fn capture(
        inner: &StateInner,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
    ) -> Self {
        Self {
            selection: engram_work_source_root_for_work(
                &inner.engram_work_source_roots,
                store,
                &binding.work_id,
            )
            .cloned(),
            journal: engram_root_journal(
                &inner.engram_named_root_journal,
                store,
                &binding.claim_id,
            )
            .cloned(),
        }
    }
}

/// How the host line telling a work's sessions that its retained naming
/// history needs repair begins (`recover_engram_authority_runs`).
const ENGRAM_RETAINED_HISTORY_REPAIR_LINE_PREFIX: &str =
    "[TermAl] Retained source-root history requires repair before a fresh evaluation:";

/// An acknowledged forward name of `work` in `store` makes that retained
/// history current, so a repair line given for exactly that store and work
/// no longer tells the truth: it is retired from every session's pending
/// host lines. Only when the work is resolved
/// (`engram_authority_work_unresolved`: current epoch, proofs, a published
/// transition, no unresolved run or journal). A line given for another store
/// or another work, every other pending line, a prompt's own text and any
/// trace stay as they are. Makes no Engram call.
pub(crate) fn retire_engram_retained_history_repair_lines_locked(
    inner: &mut StateInner,
    store: &EngramAuthorityStoreKey,
    work: &str,
) {
    if engram_authority_work_unresolved(inner, store, work) {
        return;
    }
    // A row with no repair origin has nothing to retire; leave it shared with
    // any pending immutable state cut (`matching_mut`).
    for (_, record) in inner
        .sessions
        .matching_mut(|record| !record.engram.retained_history_repair_origins.is_empty())
    {
        record
            .engram
            .retire_retained_history_repair_lines(store, work);
    }
}

#[cfg(test)]
thread_local! {
    // Manual AppState fixtures explicitly lack the production persist worker.
    // Tests can disable this allowance to exercise the stopped-writer refusal.
    pub(crate) static TEST_ENGRAM_AUTHORITY_MANUAL_WRITER: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(crate) fn engram_authority_manual_writer_allowed() -> bool {
    #[cfg(test)]
    {
        TEST_ENGRAM_AUTHORITY_MANUAL_WRITER.with(|allowed| allowed.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// The turn that manual writes of the store at `path` take.
#[cfg(test)]
pub(crate) fn engram_authority_manual_write_turn(path: &FsPath) -> Arc<std::sync::Mutex<()>> {
    static TURNS: std::sync::OnceLock<
        std::sync::Mutex<HashMap<PathBuf, Arc<std::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    TURNS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(path.to_path_buf())
        .or_default()
        .clone()
}

#[cfg(test)]
impl AppState {
    /// The durable write of a manually constructed test state, which has no
    /// writer thread: capture and write the delta here, off the state lock,
    /// then let `committed` read the wanted content back.
    ///
    /// Any other commit of such a state falls back to a synchronous write on
    /// its own thread, and that can land between this capture and this write.
    /// The metadata check then rightly refuses the older capture, and nothing
    /// is written. That commit took its image under the state lock, after this
    /// capture read its predecessor and so after the caller's change, since an
    /// earlier one would have published the predecessor this capture read. The
    /// stored bytes decide: if they hold the wanted content there is nothing
    /// left to write, and otherwise the refusal stands.
    ///
    /// Manual writes of one store take turns. An off-lock capture is the one
    /// writer that could commit an image older than another's change.
    pub(crate) fn engram_authority_manual_write(
        &self,
        committed: impl Fn(&rusqlite::Connection) -> Result<bool>,
    ) -> Result<bool> {
        let path = self.persistence_path.as_path();
        let turn = engram_authority_manual_write_turn(path);
        let _turn = turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let delta = collect_persist_delta_from_shared_state(&self.inner, 0);
        self.test_engram_authority_ack_boundary("after_delta_capture");
        let mut cache = SqlitePersistConnectionCache::new();
        match persist_delta_via_cache(&mut cache, path, &delta) {
            Ok(_) => committed(
                cache
                    .connection
                    .as_ref()
                    .expect("committed writer connection"),
            ),
            // A refused write invalidates its cached connection.
            Err(refused) if refused.is::<PersistMetadataSnapshotStale>() => {
                self.test_engram_authority_ack_boundary("after_stale_capture_refused");
                if committed(&open_sqlite_state_connection_unconfigured(path)?)? {
                    Ok(true)
                } else {
                    Err(refused)
                }
            }
            Err(error) => Err(error),
        }
    }
}

// A renewed view changes revision and fence, but not the canonical run that
// still needs reconciliation. Keep the newest view for that exact association.
pub(crate) fn engram_same_recovery_run(
    left: &EngramControlWorkBinding,
    right: &EngramControlWorkBinding,
) -> bool {
    left.work_id == right.work_id
        && left.run_id == right.run_id
        && left.claim_id == right.claim_id
        && left.root_execution_id == right.root_execution_id
}

/// The canonical proofs the naming history of `work_id` in `store` holds:
/// one per recovery run (`engram_same_recovery_run`), none without a history.
pub(crate) fn engram_work_naming_proofs<'a>(
    histories: &'a [EngramWorkNamingHistory],
    store: &'a EngramAuthorityStoreKey,
    work_id: &'a str,
) -> impl Iterator<Item = &'a EngramAuthorityProof> + 'a {
    histories
        .iter()
        .find(|history| &history.store == store && history.work_id == work_id)
        .into_iter()
        .flat_map(|history| history.proofs.iter())
}

pub(crate) fn engram_retain_recovery_run(
    runs: &mut Vec<EngramControlWorkBinding>,
    binding: &EngramControlWorkBinding,
) {
    runs.retain(|existing| !engram_same_recovery_run(existing, binding));
    runs.push(binding.clone());
}

// Discovery must not reset the fair queue on every bounded pass. Attempted
// failures still use retain_recovery_run to rotate behind the other runs.
fn engram_discover_recovery_run(
    history: &mut EngramWorkNamingHistory,
    binding: &EngramControlWorkBinding,
) {
    if history.run_is_retired(binding) {
        return;
    }
    if let Some(known) = history
        .unresolved_runs
        .iter_mut()
        .find(|known| engram_same_recovery_run(known, binding))
    {
        // A renewal still refreshes revision/fence, without moving this run.
        *known = binding.clone();
    } else {
        history.retain_recovery_run(binding);
    }
}

/// Order candidates from the shared off-lock reader projection. Preserve
/// the namer's preference and original session order without building targets.
pub(crate) fn engram_root_recovery_readers<'a>(
    readers: &[(&'a EngramReclamationSession, &EngramAuthorityStoreKey)],
    store: &EngramAuthorityStoreKey,
    namer: Option<&str>,
) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    let mut candidates = readers
        .iter()
        .filter(|(_, current)| {
            #[cfg(test)]
            engram_root_reclamation_planning_boundary("recovery_candidate", &[]);
            *current == store
        })
        .map(|(session, _)| session.id.as_str())
        .filter(|session| seen.insert(*session))
        .collect::<Vec<_>>();
    if let Some(index) = candidates.iter().position(|session| {
        #[cfg(test)]
        engram_root_reclamation_planning_boundary("recovery_preference", &[]);
        Some(*session) == namer
    }) {
        let preferred = candidates.remove(index);
        candidates.insert(0, preferred);
    }
    candidates
}

// Parity control for ordered candidates and current target validation.
#[cfg(test)]
pub(crate) fn engram_root_recovery_reader_target_locked(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    namer: Option<&str>,
) -> Option<EngramBindingTarget> {
    let snapshot = EngramRootReaderSnapshot::capture(inner);
    let readers = snapshot.readers();
    engram_root_recovery_readers(&readers, store, namer)
        .into_iter()
        .find_map(|session| {
            AppState::engram_source_root_target_locked(inner, session)
                .ok()
                .flatten()
                .filter(|target| target.settings.authority_store_key.as_ref() == Some(store))
        })
}

pub(crate) struct EngramRootEventReply {
    pub(crate) receipt: EngramNamedRootReceipt,
    pub(crate) owner: EngramAuthorityTransition,
    pub(crate) proof: EngramNamedRootReadResponse,
}

/// Issued only after the existing exact-image fence acknowledged Prepared.
/// The current owner and admission identities must still be checked at use.
#[derive(Clone)]
pub(crate) struct EngramAcknowledgedRootGuard {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) owner: EngramAuthorityTransition,
    pub(crate) runtime: Option<RuntimeToken>,
    pub(crate) connection: EngramConnectionConfig,
    pub(crate) settings: EngramProjectSettings,
}

impl EngramAcknowledgedRootGuard {
    pub(crate) fn still_withholding(&self, inner: &StateInner) -> bool {
        inner.engram_work_naming_history.iter().any(|history| {
            history.store == self.store
                && history.work_id == self.owner.binding.work_id
                && history.transition.as_ref().is_some_and(|current| {
                    current.id == self.owner.id
                        && current.version == self.owner.version
                        && current.binding == self.owner.binding
                        && current.phase != EngramAuthorityPhase::Published
                })
        }) && engram_authority_work_unresolved(inner, &self.store, &self.owner.binding.work_id)
    }
}

pub(crate) enum EngramRootEvidenceUncertainty {
    UnverifiedStore,
    UnknownProjection,
    OwnerChanged,
    CanonicalRead(ApiError),
    CanonicalHistory(ApiError),
    Publication(ApiError),
}

pub(crate) enum EngramRootReconcileOutcome {
    Confirmed,
    NoClaim,
    EvidenceWithheld {
        guard: Option<EngramAcknowledgedRootGuard>,
        reason: EngramRootEvidenceUncertainty,
    },
}

pub(crate) enum EngramRootReconcileFailure {
    AdmissionInvalid(EngramTransportError),
    Infrastructure(ApiError),
    // Keep the uncertainty's origin so legacy callers retain protocol errors,
    // while the explicit naming boundary can preserve a marked local deadline.
    EvidenceWithheld(EngramRootEvidenceUncertainty),
}

pub(crate) enum EngramAuthorityReadFailure {
    Source(ApiError),
    /// A source failure that is Engram's definitive refusal of the read
    /// (`retained_runs.rs`). Every reader but the recovery
    /// batch treats it as `Source`.
    Refused(EngramNamedRootReadRefusal, ApiError),
    /// A source failure that shows a damaged store: Engram's invalid work
    /// projection, an undecodable answer, or an answer that contradicts the
    /// run it was asked for. Every reader but the recovery batch treats it as
    /// `Source`; the batch raises the store-integrity alarm.
    Damaged(ApiError),
    AdmissionInvalid(EngramTransportError),
}

/// The canonical-history contradiction `validate_authority` reports. For an
/// Unknown projection it is a non-answer, not damage.
const ENGRAM_NAMED_ROOT_STATE_CONTRADICTS_HISTORY: &str =
    "named-root state contradicts its canonical event history";

impl EngramAuthorityReadFailure {
    pub(crate) fn into_api(self) -> ApiError {
        match self {
            Self::Source(error) | Self::Refused(_, error) | Self::Damaged(error) => error,
            Self::AdmissionInvalid(error) => ApiError::conflict(error.to_string()),
        }
    }
}

impl EngramRootReconcileFailure {
    pub(crate) fn into_transport(self) -> EngramTransportError {
        match self {
            Self::AdmissionInvalid(error) => error,
            Self::Infrastructure(error) => EngramTransportError::transport(error.message),
            Self::EvidenceWithheld(reason) => reason.into_transport(),
        }
    }
}

impl From<EngramTransportError> for EngramRootReconcileFailure {
    fn from(error: EngramTransportError) -> Self {
        Self::AdmissionInvalid(error)
    }
}

impl EngramRootEvidenceUncertainty {
    pub(crate) fn into_transport(self) -> EngramTransportError {
        match self {
            Self::UnverifiedStore => {
                EngramTransportError::local_state("claimed source-root store is unverified")
            }
            Self::UnknownProjection => {
                EngramTransportError::protocol("source-root projection is unconfirmed")
            }
            Self::OwnerChanged => {
                EngramTransportError::local_state("source-root owner changed during recovery")
            }
            Self::CanonicalRead(error)
            | Self::CanonicalHistory(error)
            | Self::Publication(error) => EngramTransportError::protocol(error.message),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramAuthorityProof {
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) read: EngramNamedRootReadResponse,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramNamingFrontier {
    pub(crate) run_id: String,
    pub(crate) run_generation: i64,
    pub(crate) claim_id: String,
    pub(crate) event_id: String,
    pub(crate) position: EngramNamedRootReadPosition,
    pub(crate) workspace_id: String,
    pub(crate) root_generation: i64,
    pub(crate) named_at: String,
    pub(crate) kind: EngramNamedRootKind,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EngramAuthorityPhase {
    Prepared,
    Candidate,
    ExactRecovery,
    Published,
}

#[derive(Clone, Copy)]
pub(crate) enum EngramNamingRead {
    RefreshLifecycle,
    ProofOnly,
}

struct EngramExactRecoveryPublication<'a> {
    target: &'a EngramBindingTarget,
    revalidate: &'a dyn Fn() -> Result<(), ApiError>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EngramAuthorityTransition {
    pub(crate) id: String,
    pub(crate) version: u64,
    pub(crate) binding: EngramControlWorkBinding,
    pub(crate) phase: EngramAuthorityPhase,
}

/// Exact materialized metadata for the entire work. In particular an absent
/// selection or journal is part of the expected content, not a missing check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EngramAuthorityImage {
    pub(crate) store: EngramAuthorityStoreKey,
    pub(crate) work_id: String,
    pub(crate) history: EngramWorkNamingHistory,
    pub(crate) selection: Option<EngramWorkSourceRoot>,
    pub(crate) journals: Vec<EngramNamedRootJournal>,
    allocation_floor: u64,
}

pub(crate) fn engram_journal_names_work(journal: &EngramNamedRootJournal, work: &str) -> bool {
    journal.work_ids().any(|id| id == work)
}

pub(crate) fn engram_authority_work_unresolved(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    work: &str,
) -> bool {
    engram_authority_work_unresolved_reason(inner, store, work).is_some()
}

/// Which condition leaves the work's authority unresolved, in the order
/// `engram_authority_work_unresolved` has always tested them.
pub(crate) fn engram_authority_work_unresolved_reason(
    inner: &StateInner,
    store: &EngramAuthorityStoreKey,
    work: &str,
) -> Option<EngramUnconfirmedRootReason> {
    let history = inner
        .engram_work_naming_history
        .iter()
        .find(|history| &history.store == store && history.work_id == work);
    let reason = match history {
        None => Some(EngramUnconfirmedRootReason::WorkHistoryMissing),
        Some(history) if history.epoch != ENGRAM_NAMING_HISTORY_EPOCH => {
            Some(EngramUnconfirmedRootReason::WorkHistoryEpoch)
        }
        Some(history) if history.proofs.is_empty() => {
            Some(EngramUnconfirmedRootReason::WorkProofMissing)
        }
        Some(history) if !history.unresolved_runs.is_empty() => {
            Some(EngramUnconfirmedRootReason::WorkRunsUnresolved)
        }
        Some(history)
            if history
                .transition
                .as_ref()
                .is_none_or(|transition| transition.phase != EngramAuthorityPhase::Published) =>
        {
            Some(EngramUnconfirmedRootReason::WorkTransitionUnpublished)
        }
        Some(_) => None,
    };
    reason.or_else(|| {
        inner
            .engram_named_root_journal
            .iter()
            .any(|journal| {
                &journal.store == store
                    && engram_journal_names_work(journal, work)
                    && journal.requires_reconciliation()
            })
            .then_some(EngramUnconfirmedRootReason::WorkJournalReconciliation)
    })
}

impl EngramAuthorityImage {
    /// Describes the exact image whose fence expired, never a later owner
    /// looked up after the off-lock wait. A first-contact guard has an owner
    /// identity even before a naming generation has been allocated.
    fn durability_identity(&self) -> Value {
        let owner = self.history.transition.as_ref();
        let claim = owner.map(|owner| owner.binding.claim_id.as_str());
        let root = self
            .journals
            .iter()
            .filter(|journal| Some(journal.claim_id.as_str()) == claim)
            .find_map(|journal| journal.pending.as_ref().map(|event| &event.root))
            .or(self
                .selection
                .as_ref()
                .filter(|root| Some(root.claim_id.as_str()) == claim))
            // Clear has removed the selection and settled its pending event
            // before the final publication fence. The immutable confirmed
            // event still names the exact generation that was cleared.
            .or_else(|| {
                self.journals
                    .iter()
                    .filter(|journal| Some(journal.claim_id.as_str()) == claim)
                    .find_map(|journal| journal.confirmed.as_ref().map(|(event, _)| &event.root))
            });
        json!({
            "workId": self.work_id,
            "claimId": claim,
            "generation": root.map(|root| root.generation),
            "ownerId": owner.map(|owner| &owner.id),
            "ownerVersion": owner.map(|owner| owner.version),
        })
    }

    pub(crate) fn capture(
        inner: &StateInner,
        store: &EngramAuthorityStoreKey,
        work: &str,
    ) -> Result<Self, ApiError> {
        let history = inner
            .engram_work_naming_history
            .iter()
            .find(|history| &history.store == store && history.work_id == work)
            .cloned()
            .ok_or_else(|| ApiError::conflict("named-root authority owner is absent"))?;
        Ok(Self {
            store: store.clone(),
            work_id: work.to_owned(),
            history,
            selection: engram_work_source_root_for_work(
                &inner.engram_work_source_roots,
                store,
                work,
            )
            .cloned(),
            journals: inner
                .engram_named_root_journal
                .iter()
                .filter(|journal| {
                    &journal.store == store && engram_journal_names_work(journal, work)
                })
                .cloned()
                .collect(),
            allocation_floor: inner.engram_source_root_generation,
        })
    }

    pub(crate) fn matches_history(&self, metadata: &PersistedState) -> bool {
        metadata
            .engram_work_naming_history
            .iter()
            .find(|history| history.store == self.store && history.work_id == self.work_id)
            == Some(&self.history)
    }

    pub(crate) fn matches_selection(&self, metadata: &PersistedState) -> bool {
        engram_work_source_root_for_work(
            &metadata.engram_work_source_roots,
            &self.store,
            &self.work_id,
        ) == self.selection.as_ref()
    }

    pub(crate) fn matches_journals(&self, metadata: &PersistedState) -> bool {
        metadata
            .engram_named_root_journal
            .iter()
            .filter(|journal| {
                journal.store == self.store && engram_journal_names_work(journal, &self.work_id)
            })
            .eq(self.journals.iter())
    }

    pub(crate) fn matches_allocation_floor(&self, metadata: &PersistedState) -> bool {
        // Other work may allocate while this scoped image is in flight;
        // only lowering the watermark would fail to preserve our image.
        metadata.engram_source_root_generation >= self.allocation_floor
    }

    pub(crate) fn matches_metadata(&self, metadata: &PersistedState) -> bool {
        self.matches_history(metadata)
            && self.matches_selection(metadata)
            && self.matches_journals(metadata)
            && self.matches_allocation_floor(metadata)
    }

    /// True when `metadata` holds a later owner of this work than the image,
    /// so no write can ever match the image again: owner versions only grow.
    /// A phase change at the same version is not one, and neither is an
    /// absent history, which proves no later owner; that fence keeps waiting.
    pub(crate) fn is_superseded_by_metadata(&self, metadata: &PersistedState) -> bool {
        metadata
            .engram_work_naming_history
            .iter()
            .find(|history| history.store == self.store && history.work_id == self.work_id)
            .is_some_and(|current| current.owner_version > self.history.owner_version)
    }

    pub(crate) fn still_owned(&self, inner: &StateInner) -> bool {
        Self::capture(inner, &self.store, &self.work_id).is_ok_and(|current| {
            current.history == self.history
                && current.selection == self.selection
                && current.journals == self.journals
                && current.allocation_floor >= self.allocation_floor
        })
    }
}

impl EngramNamedRootReadResponse {
    pub(crate) fn validate_authority(
        &self,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
    ) -> Result<(), ApiError> {
        let feed = |position: &EngramNamedRootReadPosition| {
            position.feed.kind == "run_execution" && position.feed.id == binding.run_id
        };
        if self.project_id != store.project_id
            || self.work_id != binding.work_id
            || self.run_id != binding.run_id
            || self.claim_id != binding.claim_id
            || self.root_execution_id != binding.root_execution_id
            || self.run.generation <= 0
            || !feed(&self.read_cut)
            || self.read_cut.position < 0
            || !matches!(
                self.run.state.as_str(),
                "open" | "claimed" | "active" | "completed" | "cancelled"
            )
        {
            return Err(ApiError::bad_gateway(
                "named-root read has a contradictory canonical run association",
            ));
        }
        if let Some(event) = &self.latest_event {
            if event.event.is_empty()
                || !feed(&event.position)
                || event.position.position <= 0
                || event.position.position > self.read_cut.position
                || event.generation <= 0
                || event.workspace_id.is_empty()
                || chrono::DateTime::parse_from_rfc3339(&event.named_at).is_err()
            {
                return Err(ApiError::bad_gateway(
                    "named-root read has malformed canonical event history",
                ));
            }
        }
        let consistent = match &self.named_root {
            EngramNamedRootState::Unknown => false,
            EngramNamedRootState::Bound {
                workspace_id,
                generation,
                named_at,
            } => self.latest_event.as_ref().is_some_and(|event| {
                event.kind == EngramNamedRootKind::Bound
                    && event.workspace_id == *workspace_id
                    && event.generation == *generation
                    && engram_named_at_matches(&event.named_at, named_at)
            }),
            EngramNamedRootState::UnboundByRelease {
                last_generation,
                released_at_position,
            } => self.latest_event.as_ref().is_some_and(|event| {
                *last_generation == event.generation
                    && *released_at_position > event.position.position
                    && *released_at_position <= self.read_cut.position
            }),
            EngramNamedRootState::None => self.latest_event.as_ref().is_none_or(|event| {
                event.kind == EngramNamedRootKind::Ended
                    || matches!(self.run.state.as_str(), "completed" | "cancelled")
            }),
        };
        if !consistent {
            return Err(ApiError::bad_gateway(
                ENGRAM_NAMED_ROOT_STATE_CONTRADICTS_HISTORY,
            ));
        }
        Ok(())
    }

    pub(crate) fn frontier(&self) -> Option<EngramNamingFrontier> {
        self.latest_event
            .as_ref()
            .map(|event| EngramNamingFrontier {
                run_id: self.run_id.clone(),
                run_generation: self.run.generation,
                claim_id: self.claim_id.clone(),
                event_id: event.event.clone(),
                position: event.position.clone(),
                workspace_id: event.workspace_id.clone(),
                root_generation: event.generation,
                named_at: event.named_at.clone(),
                kind: event.kind,
            })
    }
}

impl EngramWorkNamingHistory {
    fn conflicting_run_ordinal(
        &self,
        read: &EngramNamedRootReadResponse,
    ) -> Option<&EngramNamingFrontier> {
        self.frontier.as_ref().filter(|frontier| {
            frontier.run_id != read.run_id && frontier.run_generation >= read.run.generation
        })
    }
}

/// The event position orders only this run; the run ordinal orders only this
/// work/store. Neither is the local historical invalidation revision.
/// What a new proof of `binding`'s run must keep of the one already acknowledged.
pub(crate) fn engram_proof_keeps_acknowledged_history(
    history: &EngramWorkNamingHistory,
    binding: &EngramControlWorkBinding,
    proof: &EngramNamedRootReadResponse,
) -> Result<(), ApiError> {
    if let Some(previous) = history
        .proofs
        .iter()
        .find(|previous| engram_same_recovery_run(&previous.binding, binding))
    {
        if proof.read_cut.position < previous.read.read_cut.position {
            return Err(ApiError::conflict(
                "canonical recovery proof moved behind its acknowledged cut",
            ));
        }
        if let Some(event) = &previous.read.latest_event
            && proof
                .latest_event
                .as_ref()
                .is_none_or(|next| next.position.position < event.position.position)
        {
            return Err(ApiError::conflict(
                "canonical recovery proof lost acknowledged event history",
            ));
        }
    }
    Ok(())
}

pub(crate) fn engram_learn_canonical_history(
    history: &mut EngramWorkNamingHistory,
    read: &EngramNamedRootReadResponse,
) -> Result<(), ApiError> {
    let Some(next) = read.frontier() else {
        if history.epoch != ENGRAM_NAMING_HISTORY_EPOCH && history.known_generation > 0 {
            return Err(ApiError::conflict(
                "legacy naming origin is unexplained; recover its original run association or obtain explicit repair before a fresh evaluation",
            ));
        }
        if history.epoch != ENGRAM_NAMING_HISTORY_EPOCH {
            history.revision = history
                .revision
                .checked_add(1)
                .ok_or_else(|| ApiError::internal("named-root history revision exhausted"))?;
        }
        history.epoch = ENGRAM_NAMING_HISTORY_EPOCH;
        return Ok(());
    };
    let mut new_naming = true;
    if let Some(previous) = &history.frontier {
        if next.run_id == previous.run_id && next.run_generation != previous.run_generation {
            return Err(ApiError::bad_gateway(
                "canonical run ordinal changed for an existing run identity",
            ));
        }
        if next.run_generation < previous.run_generation {
            return Ok(());
        }
        if next.run_generation == previous.run_generation {
            if next.run_id != previous.run_id {
                return Err(ApiError::bad_gateway(
                    "equal run ordinals identify different canonical runs",
                ));
            }
            if next.position.position < previous.position.position {
                return Ok(());
            }
            if next.position.position == previous.position.position {
                if next.event_id != previous.event_id
                    || next.claim_id != previous.claim_id
                    || next.kind != previous.kind
                    || next.workspace_id != previous.workspace_id
                    || next.root_generation != previous.root_generation
                    || !engram_named_at_matches(&next.named_at, &previous.named_at)
                {
                    return Err(ApiError::bad_gateway(
                        "equal run-feed positions identify different naming events",
                    ));
                }
                return Ok(());
            }
            if next.claim_id != previous.claim_id {
                return Err(ApiError::bad_gateway(
                    "canonical run changed its naming claim",
                ));
            }
            if next.event_id == previous.event_id {
                return Err(ApiError::bad_gateway(
                    "one naming event has different canonical positions",
                ));
            }
            let same_binding = next.workspace_id == previous.workspace_id
                && next.root_generation == previous.root_generation
                && engram_named_at_matches(&next.named_at, &previous.named_at);
            if next.kind == EngramNamedRootKind::Ended && same_binding {
                new_naming = false;
            }
            if next.root_generation < previous.root_generation
                || next.root_generation == previous.root_generation
                    && (next.kind != EngramNamedRootKind::Ended || !same_binding)
            {
                return Err(ApiError::bad_gateway(
                    "later canonical event contradicts this claim's binding order",
                ));
            }
        }
    }
    if new_naming || history.epoch != ENGRAM_NAMING_HISTORY_EPOCH {
        history.revision = history
            .revision
            .checked_add(1)
            .ok_or_else(|| ApiError::internal("named-root history revision exhausted"))?;
    }
    history.known_generation = history
        .known_generation
        .max(u64::try_from(next.root_generation).unwrap_or(0));
    history.frontier = Some(next);
    history.epoch = ENGRAM_NAMING_HISTORY_EPOCH;
    Ok(())
}

impl AppState {
    // Stop may temporarily borrow the exact runtime while its outcome is
    // unknown. This is identity only: the existing Stop/admission handoff
    // barrier still decides whether delivery can proceed after it settles.
    pub(crate) fn engram_root_runtime_is_current(
        record: &SessionRecord,
        expected: &Option<RuntimeToken>,
    ) -> bool {
        record.runtime.runtime_token() == *expected
            || (expected.is_some()
                && record.runtime.runtime_token().is_none()
                && record.runtime_stop_in_progress
                && record.runtime_stop_owner.as_ref().is_some_and(|owner| {
                    owner.kind == RuntimeStopOwnerKind::UserStop
                        && owner.token == *expected
                        && owner.generation == record.runtime_stop_generation
                }))
    }

    pub(crate) fn engram_root_work_is_current_locked(
        inner: &StateInner,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        guard: Option<&EngramAcknowledgedRootGuard>,
    ) -> bool {
        let Some(index) = inner.find_session_index(&target.connection.session_id) else {
            return false;
        };
        let record = &inner.sessions[index];
        // Root evidence belongs to this exact connection, runtime and work
        // association. Observation settings grant no naming authority.
        let current = Self::engram_source_root_target_locked(inner, &target.connection.session_id)
            .ok()
            .flatten();
        current.as_ref().is_some_and(|current| {
            current.connection == target.connection
                && current
                    .settings
                    .same_work_service_settings(&target.settings)
        }) && Self::engram_root_runtime_is_current(record, &target.runtime_snapshot)
            && record.engram.work_binding.as_ref() == binding
            && guard.is_none_or(|guard| {
                Self::engram_root_runtime_is_current(record, &guard.runtime)
                    && guard.connection == target.connection
                    && guard.settings.same_work_service_settings(&target.settings)
            })
    }

    pub(crate) fn apply_engram_root_withholding_until(
        &self,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        mut guard: Option<EngramAcknowledgedRootGuard>,
        deadline: std::time::Instant,
    ) -> Result<(), EngramRootReconcileFailure> {
        let identity_current = |inner: &StateInner, guard: Option<&EngramAcknowledgedRootGuard>| {
            Self::engram_root_work_is_current_locked(inner, target, binding, guard)
        };
        {
            let inner = self.inner.lock().expect("state mutex poisoned");
            if !identity_current(&inner, guard.as_ref()) {
                return Err(EngramTransportError::local_state(
                    "source uncertainty belongs to an invalid admission owner",
                )
                .into());
            }
        }
        if target.settings.authority_store_key.is_some()
            && guard.as_ref().is_none_or(|guard| {
                !guard.still_withholding(&self.inner.lock().expect("state mutex poisoned"))
            })
        {
            // A successor's publication invalidates the old proof's lifetime.
            // Establish a new acknowledged obligation, never reuse its token
            // to overwrite a successor's admission or assume on-disk guard state.
            guard = self.guard_engram_root_read_classified_until(target, binding, deadline)?;
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if !identity_current(&inner, guard.as_ref())
            || (target.settings.authority_store_key.is_some()
                && guard
                    .as_ref()
                    .is_none_or(|guard| !guard.still_withholding(&inner)))
        {
            return Err(EngramTransportError::local_state(
                "source uncertainty has no current acknowledged recovery guard",
            )
            .into());
        }
        let index = inner
            .find_session_index(&target.connection.session_id)
            .expect("validated source uncertainty session");
        inner.sessions[index].engram.named_root = Some(EngramNamedRootState::Unknown);

        // Prepared/Candidate plus its exact retained association is the
        // acknowledged restart guard. Restoration/capture readers withhold
        // it; the independent admission fence still gates provider handoff.
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn guard_engram_root_read(
        &self,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        budget: Duration,
    ) -> Result<(), EngramTransportError> {
        let clock = self.engram_budget_clock();
        self.guard_engram_root_read_until(target, binding, clock.now() + budget)
            .map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn guard_engram_root_read_until(
        &self,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        deadline: std::time::Instant,
    ) -> Result<Option<EngramAcknowledgedRootGuard>, EngramTransportError> {
        self.guard_engram_root_read_classified_until(target, binding, deadline)
            .map_err(EngramRootReconcileFailure::into_transport)
    }

    /// The guard a naming takes before reading the claim's lifecycle. Unlike
    /// the other guard reads, a naming whose session still holds the same
    /// connection and work binding prepares a fresh authority image when
    /// another owner superseded the one it prepared: nothing has been sent
    /// yet, and the naming's own budget bounds the retries. Failures stay
    /// classified, as the other guard reads' are, so the caller can keep a
    /// typed durability outcome.
    pub(crate) fn guard_engram_root_read_for_naming_classified_until(
        &self,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        deadline: std::time::Instant,
    ) -> Result<Option<EngramAcknowledgedRootGuard>, EngramRootReconcileFailure> {
        self.guard_engram_root_read_inner_until(target, binding, deadline, true)
    }

    pub(crate) fn guard_engram_root_read_classified_until(
        &self,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        deadline: std::time::Instant,
    ) -> Result<Option<EngramAcknowledgedRootGuard>, EngramRootReconcileFailure> {
        self.guard_engram_root_read_inner_until(target, binding, deadline, false)
    }

    fn guard_engram_root_read_inner_until(
        &self,
        target: &EngramBindingTarget,
        binding: Option<&EngramControlWorkBinding>,
        deadline: std::time::Instant,
        retry_superseded: bool,
    ) -> Result<Option<EngramAcknowledgedRootGuard>, EngramRootReconcileFailure> {
        let Some((store, binding)) = target.settings.authority_store_key.as_ref().zip(binding)
        else {
            return Ok(None);
        };
        let runtime = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(&target.connection.session_id)
                .ok_or_else(|| {
                    EngramTransportError::local_state("source-root guard session disappeared")
                })?;
            if !Self::engram_root_runtime_is_current(
                &inner.sessions[index],
                &target.runtime_snapshot,
            ) {
                return Err(EngramTransportError::local_state(
                    "source-root guard belongs to an earlier runtime",
                )
                .into());
            }
            target.runtime_snapshot.clone()
        };
        let prepared = if retry_superseded {
            self.prepare_engram_authority_retrying_supersession_until(
                store,
                binding,
                deadline,
                |inner| {
                    Self::engram_source_root_target_locked(inner, &target.connection.session_id)
                        .ok()
                        .flatten()
                        .is_some_and(|current| {
                            current.connection == target.connection
                                && current.work_binding == target.work_binding
                        })
                },
            )
        } else {
            self.prepare_engram_authority_until(store, binding, deadline)
        };
        let owner = prepared.map_err(EngramRootReconcileFailure::Infrastructure)?;
        let inner = self.inner.lock().expect("state mutex poisoned");
        let current = Self::engram_source_root_target_locked(&inner, &target.connection.session_id)
            .ok()
            .flatten();
        let index = inner
            .find_session_index(&target.connection.session_id)
            .ok_or_else(|| {
                EngramTransportError::local_state("source-root guard session disappeared")
            })?;
        if current.as_ref().is_none_or(|current| {
            current.connection != target.connection
                || !current
                    .settings
                    .same_work_service_settings(&target.settings)
        }) || !Self::engram_root_runtime_is_current(&inner.sessions[index], &runtime)
        {
            return Err(EngramTransportError::local_state(
                "source-root guard admission authority changed",
            )
            .into());
        }
        Ok(Some(EngramAcknowledgedRootGuard {
            store: store.clone(),
            owner,
            runtime,
            connection: target.connection.clone(),
            settings: target.settings.clone(),
        }))
    }

    pub(crate) fn learn_engram_authority_locked(
        inner: &mut StateInner,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        proof: &EngramNamedRootReadResponse,
    ) -> Result<(), ApiError> {
        let history = inner
            .engram_work_naming_history
            .find_mut(|history| &history.store == store && history.work_id == owner.binding.work_id)
            .ok_or_else(|| ApiError::conflict("named-root authority owner disappeared"))?;
        if history
            .transition
            .as_ref()
            .is_none_or(|current| current.id != owner.id || current.version != owner.version)
        {
            return Err(ApiError::conflict(
                ENGRAM_AUTHORITY_RESPONSE_SUPERSEDED_ERROR,
            ));
        }
        let binding = history
            .unresolved_runs
            .iter()
            .find(|binding| binding.run_id == proof.run_id && binding.claim_id == proof.claim_id)
            .or_else(|| {
                (owner.binding.run_id == proof.run_id && owner.binding.claim_id == proof.claim_id)
                    .then_some(&owner.binding)
            })
            .cloned()
            .ok_or_else(|| {
                ApiError::conflict("canonical proof has no retained recovery association")
            })?;
        if history.run_is_retired(&binding) {
            return Err(ApiError::conflict(
                "a retired run cannot update canonical naming history",
            ));
        }
        proof.validate_authority(store, &binding)?;
        engram_proof_keeps_acknowledged_history(history, &binding, proof)?;
        engram_learn_canonical_history(history, proof)?;
        history
            .proofs
            .retain(|previous| !engram_same_recovery_run(&previous.binding, &binding));
        history.proofs.push(EngramAuthorityProof {
            binding: binding.clone(),
            read: proof.clone(),
        });
        // This discharges the read obligation only. Pending mutation payloads
        // remain in the journal and independently keep the common guard closed.
        history
            .unresolved_runs
            .retain(|pending| !engram_same_recovery_run(pending, &binding));
        if history.unresolved_runs.is_empty() {
            history.recovery_reason = None;
        }
        Ok(())
    }

    /// All retained associations participate, even if the original session
    /// disappeared before creating a journal. One owner and one eventual
    /// complete-image ACK cover this bounded batch; reads never adopt focus.
    pub(crate) fn recover_engram_authority_batch_until(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
        settle_abandoned_writes: bool,
        reclamation: Option<(&EngramWorkSourceRoot, &EngramRootReclamationRoute)>,
    ) -> Result<EngramSelectionRead, ApiError> {
        self.recover_engram_authority_batch_admitting_until(
            store,
            owner,
            deadline,
            None,
            settle_abandoned_writes,
            reclamation,
        )
    }

    fn recover_engram_authority_batch_admitting_until(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
        admission_deadline: Option<std::time::Instant>,
        settle_abandoned_writes: bool,
        reclamation: Option<(&EngramWorkSourceRoot, &EngramRootReclamationRoute)>,
    ) -> Result<EngramSelectionRead, ApiError> {
        let required_selection = reclamation.map(|(root, _)| root);
        let mut selection_read = EngramSelectionRead::NotRead;
        let clock = self.engram_budget_clock();
        let budget = deadline.saturating_duration_since(clock.now());
        let (reader_snapshot, namer, runs, pending) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let history = inner
                .engram_work_naming_history
                .iter()
                .find(|history| &history.store == store && history.work_id == owner.binding.work_id)
                .ok_or_else(|| ApiError::conflict("recovery history disappeared"))?;
            if history
                .transition
                .as_ref()
                .is_none_or(|current| current.id != owner.id || current.version != owner.version)
            {
                return Err(ApiError::conflict(
                    "recovery batch belongs to an earlier owner",
                ));
            }
            let runs = history
                .unresolved_runs
                .iter()
                .filter(|binding| {
                    required_selection.is_none_or(|root| {
                        binding.work_id == root.work_id
                            && binding.claim_id == root.claim_id
                            && engram_same_recovery_run(binding, &owner.binding)
                    })
                })
                .take(8)
                .cloned()
                .collect::<Vec<_>>();
            // An empty batch has no canonical fact with which to settle a
            // pending intent. Do not scan the reader inventory for no work.
            if runs.is_empty() {
                return Ok(selection_read);
            }
            let namer = inner
                .engram_work_source_roots
                .iter()
                .find(|root| {
                    &root.store == store
                        && root.work_id == owner.binding.work_id
                        && root.claim_id == owner.binding.claim_id
                })
                .map(|root| root.named_by_session.clone());
            let pending = if settle_abandoned_writes {
                inner
                    .engram_named_root_journal
                    .iter()
                    .inspect(|_| {
                        #[cfg(test)]
                        engram_root_reclamation_planning_boundary("recovery_pending_journal", &[]);
                    })
                    .filter(|journal| {
                        &journal.store == store
                            && journal.read_binding.as_ref().is_some_and(|binding| {
                                runs.iter()
                                    .any(|run| engram_same_recovery_run(run, binding))
                            })
                    })
                    .filter_map(|journal| journal.pending.clone())
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            (
                EngramRootReaderSnapshot::capture(&inner),
                namer,
                runs,
                pending,
            )
        };
        // Cross-table indexing and all candidate decisions happen without
        // StateInner. This projection carries no executable authority.
        let readers = reader_snapshot.readers();
        let candidates = engram_root_recovery_readers(&readers, store, namer.as_deref());
        #[cfg(test)]
        engram_root_reclamation_planning_boundary("recovery_selected", &[]);
        let require_current_owner = |inner: &StateInner| {
            if !inner.engram_work_naming_history.iter().any(|history| {
                &history.store == store
                    && history.work_id == owner.binding.work_id
                    && history.transition.as_ref().is_some_and(|current| {
                        current.id == owner.id && current.version == owner.version
                    })
            }) {
                return Err(ApiError::conflict(
                    "recovery batch was superseded during reader selection",
                ));
            }
            Ok(())
        };
        let mut target = None;
        if candidates.is_empty() {
            let inner = self.inner.lock().expect("state mutex poisoned");
            require_current_owner(&inner)?;
        }
        for session in candidates {
            let current = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                require_current_owner(&inner)?;
                // A candidate is not authority. Rebuild once per candidate,
                // releasing state before trying a successor on refusal.
                Self::engram_source_root_target_locked(&inner, session)
                    .ok()
                    .flatten()
                    .filter(|target| target.settings.authority_store_key.as_ref() == Some(store))
            };
            if current.is_some() {
                target = current;
                break;
            }
        }
        // Raw snapshot membership cannot establish reporter availability.
        // Revalidate each bounded intent separately, including exclusions.
        let abandoned = pending
            .into_iter()
            .filter(|intent| {
                let inner = self.inner.lock().expect("state mutex poisoned");
                !Self::engram_root_reporter_available(&inner, intent)
            })
            .collect::<Vec<_>>();
        let reserve = budget / 4;
        // Console lines are written after the state guard is released:
        // a slow console must not extend the lock every session waits on.
        let mut console = EngramRetainedRunConsole {
            state: self,
            lines: Vec::new(),
        };
        for (index, binding) in runs.into_iter().enumerate() {
            // The outer maintenance owner already admitted the first run.
            // Additional associations are new work, not completion of it.
            if index > 0 && admission_deadline.is_some_and(|until| clock.now() >= until) {
                break;
            }
            let left = deadline.saturating_duration_since(clock.now());
            let Some(_read_budget) = left.checked_sub(reserve).filter(|left| !left.is_zero())
            else {
                break;
            };
            let (selection_snapshot, journal_snapshot) = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                (
                    inner
                        .engram_work_source_roots
                        .iter()
                        .filter(|root| {
                            &root.store == store
                                && root.work_id == binding.work_id
                                && root.claim_id == binding.claim_id
                        })
                        .cloned()
                        .collect::<Vec<_>>(),
                    inner
                        .engram_named_root_journal
                        .iter()
                        .inspect(|_| {
                            #[cfg(test)]
                            engram_root_reclamation_planning_boundary(
                                "recovery_snapshot_journal",
                                &[],
                            );
                        })
                        .filter(|journal| {
                            &journal.store == store
                                && journal.read_binding.as_ref().is_some_and(|retained| {
                                    engram_same_recovery_run(retained, &binding)
                                })
                        })
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            };
            if required_selection.is_some_and(|required| {
                required.work_id == binding.work_id && !selection_snapshot.contains(required)
            }) {
                return Err(ApiError::conflict(
                    "the caller's retained selection was replaced before its canonical read",
                ));
            }
            if reclamation.is_some_and(|(root, route)| {
                let inner = self.inner.lock().expect("state mutex poisoned");
                !engram_root_reclamation_route_current(&inner, root, route)
            }) {
                return Err(ApiError::conflict(
                    "the reclamation owner changed or became active before its canonical read",
                ));
            }
            // Engram's definitive refusal of this read, or a sign of a damaged
            // store, kept beside the error for the settlement below.
            let mut refusal = None;
            let mut damaged = false;
            let result = match target.as_ref() {
                None => Err(ApiError::conflict(
                    "retained named-root run needs an authorized reader in its original store",
                )),
                Some(target) => self
                    .read_engram_authority_fact_classified_until(
                        target,
                        &binding,
                        deadline - reserve,
                    )
                    .map_err(|failure| match failure {
                        EngramAuthorityReadFailure::Refused(refused, error) => {
                            refusal = Some(refused);
                            error
                        }
                        EngramAuthorityReadFailure::Damaged(error) => {
                            damaged = true;
                            error
                        }
                        failure => failure.into_api(),
                    }),
            };
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // Engram refusing the read because a newer claim replaced this one
            // is the disposition pass's proof (engram/named_root/capacity.rs).
            if result
                .as_ref()
                .err()
                .is_some_and(|error| engram_named_root_read_refusal_closes_claim(&error.message))
            {
                engram_named_root_record_refused_claim_locked(&mut inner, store, &binding.claim_id);
            }
            let selection_current = inner
                .engram_work_source_roots
                .iter()
                .filter(|root| {
                    &root.store == store
                        && root.work_id == binding.work_id
                        && root.claim_id == binding.claim_id
                })
                .cloned()
                .collect::<Vec<_>>();
            let journal_current = inner
                .engram_named_root_journal
                .iter()
                .inspect(|_| {
                    #[cfg(test)]
                    engram_root_reclamation_planning_boundary("recovery_current_journal", &[]);
                })
                .filter(|journal| {
                    &journal.store == store
                        && journal
                            .read_binding
                            .as_ref()
                            .is_some_and(|retained| engram_same_recovery_run(retained, &binding))
                })
                .cloned()
                .collect::<Vec<_>>();
            let reader_current = target.as_ref().is_some_and(|target| {
                Self::engram_source_root_target_locked(&inner, &target.connection.session_id)
                    .ok()
                    .flatten()
                    .is_some_and(|current| {
                        current.connection == target.connection
                            && current.settings.authority_store_key.as_ref() == Some(store)
                    })
            });
            let route_current = reclamation.is_none_or(|(root, route)| {
                engram_root_reclamation_route_current(&inner, root, route)
            });
            let current_owner_appeared = reclamation.is_some_and(|(root, route)| {
                matches!(route, EngramRootReclamationRoute::Unfocused)
                    && engram_named_root_current_owner(&inner, root).is_some()
            });
            let held = engram_recovery_run_held_locked(&inner, &binding);
            // A definitive refusal retires the run only when its root
            // journals settle with it; a live reporter's intent keeps it.
            let retirable = refusal.is_some() && reader_current && route_current && !held;
            let journals_settle = retirable
                && engram_refused_run_journals_settle_locked(&inner, store, &binding, &abandoned);
            let current = inner
                .engram_work_naming_history
                .find_mut(|history| {
                    &history.store == store
                        && history.work_id == owner.binding.work_id
                        && history.transition.as_ref().is_some_and(|current| {
                            current.id == owner.id && current.version == owner.version
                        })
                })
                .ok_or_else(|| ApiError::conflict("recovery batch was superseded during I/O"))?;
            match result {
                // Engram's definitive refusal, answered by a reader of this
                // very store that is still current, settles a run no session
                // holds: it can never be read, so it no longer blocks the work.
                Err(error) if journals_settle => {
                    let refused = refusal.expect("checked refusal");
                    if required_selection.is_some() {
                        selection_read = EngramSelectionRead::Failed(error.message.clone());
                    }
                    current.retire_recovery_run(&binding, refused, store, &error.message);
                    let observer = target
                        .as_ref()
                        .expect("a current reader")
                        .connection
                        .session_id
                        .clone();
                    engram_settle_refused_run_journals_locked(
                        &mut inner, store, &binding, refused, &observer,
                    );
                    if refused == EngramNamedRootReadRefusal::OtherProject {
                        console.lines.push(format!(
                            "engram> host-binding bug: Engram places retained run {} / claim {} \
                             of work {} in another project than {}; the run is retired",
                            binding.run_id, binding.claim_id, binding.work_id, store.project_id
                        ));
                    }
                }
                Err(error) => {
                    // A failed association moves behind the others. Saving
                    // this image makes restart/refresh retries fair too.
                    current.retain_recovery_run(&binding);
                    let message = if retirable {
                        format!(
                            "{}; Engram refused it definitively, but a root journal of this run \
                             still holds an unsettled naming intent",
                            error.message
                        )
                    } else {
                        error.message.clone()
                    };
                    // Each new reason is reported once, not on every pass.
                    let new = current.note_unresolved_run(&binding, &message, damaged);
                    if required_selection.is_some() {
                        selection_read = EngramSelectionRead::Failed(message);
                    }
                    if new && damaged {
                        console.lines.push(format!(
                            "engram> {ENGRAM_STORE_INTEGRITY_ALARM}: retained run {} / claim {} of \
                             work {} in store {}: {}",
                            binding.run_id,
                            binding.claim_id,
                            binding.work_id,
                            store.database_path.display(),
                            error.message
                        ));
                    }
                    if new && refusal == Some(EngramNamedRootReadRefusal::OtherProject) {
                        console.lines.push(format!(
                            "engram> host-binding bug: Engram places retained run {} / claim {} \
                             of work {} in another project than {}; the run stays retained",
                            binding.run_id, binding.claim_id, binding.work_id, store.project_id
                        ));
                    }
                }
                Ok(proof) => {
                    // A canonical answer authorizes only the image read for.
                    // A new selection or a newly executable intent survives.
                    if selection_current != selection_snapshot
                        || journal_current != journal_snapshot
                        || !reader_current
                        || !route_current
                    {
                        current.retain_recovery_run(&binding);
                        let reason = if current_owner_appeared {
                            "a current owner appeared during canonical read; entry retained"
                        } else {
                            "retained selection, journal, reader authority or reconciliation owner changed during canonical read"
                        };
                        current.recovery_reason = Some(reason.to_owned());
                        if required_selection.is_some() {
                            selection_read = EngramSelectionRead::Failed(reason.to_owned());
                        }
                        continue;
                    }
                    if let Err(error) =
                        Self::learn_engram_authority_locked(&mut inner, store, owner, &proof)
                    {
                        let history = inner
                            .engram_work_naming_history
                            .find_mut(|history| {
                                &history.store == store && history.work_id == binding.work_id
                            })
                            .expect("owned recovery history");
                        history.retain_recovery_run(&binding);
                        // A canonical contradiction is reported as a gateway
                        // failure; a superseded owner or a missing association
                        // as a conflict.
                        let damaged = error.status == StatusCode::BAD_GATEWAY;
                        if history.note_unresolved_run(&binding, &error.message, damaged) && damaged
                        {
                            console.lines.push(format!(
                                "engram> {ENGRAM_STORE_INTEGRITY_ALARM}: retained run {} / claim {} \
                                 of work {} in store {}: {}",
                                binding.run_id, binding.claim_id, binding.work_id,
                                store.database_path.display(), error.message
                            ));
                        }
                        if required_selection.is_some() {
                            selection_read = EngramSelectionRead::Failed(error.message);
                        }
                        continue;
                    }
                    if required_selection.is_some() {
                        selection_read = EngramSelectionRead::Confirmed {
                            claim_fence: proof.claim.as_ref().and_then(|claim| claim.fence),
                        };
                    }
                    // Only exact committed/superseded intent history, a superseded
                    // fence or a closed lifecycle settles a potentially executable write.
                    // Keep its original bytes as readback, never a receipt.
                    let lifecycle_closed =
                        matches!(proof.run.state.as_str(), "completed" | "cancelled")
                            || matches!(
                                proof.named_root,
                                EngramNamedRootState::UnboundByRelease { .. }
                            );
                    let caller_owns_binding = target
                        .as_ref()
                        .and_then(|target| target.work_binding.as_ref())
                        .is_some_and(|current| engram_same_recovery_run(current, &binding));
                    for journal_index in 0..inner.engram_named_root_journal.len() {
                        #[cfg(test)]
                        engram_root_reclamation_planning_boundary("recovery_settle_journal", &[]);
                        let action = {
                            let journal = &inner.engram_named_root_journal[journal_index];
                            if &journal.store != store
                                || !journal.read_binding.as_ref().is_some_and(|retained| {
                                    engram_same_recovery_run(retained, &binding)
                                })
                            {
                                0u8
                            } else if settle_abandoned_writes
                                && !caller_owns_binding
                                && (proof.definitively_unbound() || lifecycle_closed)
                                && journal.pending.as_ref().is_some_and(|intent| {
                                    abandoned.contains(intent) && proof.settles_intent(intent)
                                })
                            {
                                1u8
                            } else if journal.pending.is_none()
                                && proof.covers(journal)
                                && proof.definitively_unbound()
                            {
                                2u8
                            } else {
                                0u8
                            }
                        };
                        match action {
                            1 => {
                                let journal = &mut inner.engram_named_root_journal[journal_index];
                                if let Some(intent) = journal.pending.take() {
                                    journal.reconciliation = Some(EngramRootReconciliation {
                                        intent,
                                        state: proof.named_root.clone(),
                                        observed_by: target
                                            .as_ref()
                                            .expect("validated reader")
                                            .connection
                                            .session_id
                                            .clone(),
                                        observed_at: chrono::Utc::now()
                                            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                                        settled: true,
                                    });
                                    journal.retire(EngramRootRetirement::Unbound);
                                }
                            }
                            2 => {
                                inner.engram_named_root_journal[journal_index]
                                    .retire(EngramRootRetirement::Unbound);
                            }
                            _ => {}
                        }
                    }
                    for root in &selection_snapshot {
                        let associated = engram_root_journal(
                            &inner.engram_named_root_journal,
                            store,
                            &root.claim_id,
                        )
                        .is_some_and(|journal| {
                            journal.pending.is_none()
                                && journal.read_binding.as_ref().is_some_and(|retained| {
                                    engram_same_recovery_run(retained, &binding)
                                })
                        });
                        if associated {
                            engram_retire_exact_root_locked(&mut inner, root, &binding, &proof);
                        }
                    }
                }
            }
        }
        Ok(selection_read)
    }

    /// Restart and reconnect/refresh maintenance also enumerates bare guards,
    /// not just removed-session journals. Current focus is never substituted.
    /// Work whose retained history predates the current naming epoch gets
    /// the repair line (`ENGRAM_RETAINED_HISTORY_REPAIR_LINE_PREFIX`), which an
    /// acknowledged forward name of that work retires
    /// (`retire_engram_retained_history_repair_lines_locked`).
    pub(crate) fn recover_engram_authority_runs(&self, session_id: &str, budget: Duration) {
        self.recover_engram_authority_runs_preferring(session_id, None, budget);
    }

    /// The same bounded pass, reading the retained run of `preferred` work
    /// first when it has one (a turn opening of that work).
    fn recover_engram_authority_runs_preferring(
        &self,
        session_id: &str,
        preferred: Option<&str>,
        budget: Duration,
    ) {
        let _ = self.recover_engram_authority_work_batch(session_id, preferred, budget, None);
    }

    /// A startup sweep supplies its remaining work so a bounded pass cannot
    /// repeatedly spend its budget on an already-attempted failure. Return
    /// only work actually reached before the deadline, not just selected work.
    pub(crate) fn recover_engram_authority_work_batch(
        &self,
        session_id: &str,
        preferred: Option<&str>,
        budget: Duration,
        remaining_work: Option<&BTreeSet<String>>,
    ) -> BTreeSet<String> {
        let clock = self.engram_budget_clock();
        // Stop admitting new work after the existing maintenance share.
        // An admitted work item keeps its own operation window below.
        let deadline = clock.now() + budget.min(Duration::from_secs(2));
        let (store, runs, root_runs) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(store) = Self::engram_source_root_target_locked(&inner, session_id)
                .ok()
                .flatten()
                .and_then(|target| target.settings.authority_store_key)
            else {
                return BTreeSet::new();
            };
            // A retired run's journal that some path reopened is settled here:
            // that run is never read again, so no read could settle it.
            if engram_settle_reopened_retired_journals_locked(&mut inner) {
                let _ = self.persist_tx.send(PersistRequest::Delta);
            }
            let repairs = inner
                .engram_work_naming_history
                .iter()
                .filter(|history| {
                    history.store == store
                        && history.epoch != ENGRAM_NAMING_HISTORY_EPOCH
                        && history.known_generation > 0
                        && history.unresolved_runs.is_empty()
                        && history.transition.is_none()
                })
                .map(|history| (history.work_id.clone(), history.recovery_reason.clone()))
                .collect::<Vec<_>>();
            for (work, reason) in repairs {
                // Detach only the rows written (`matching_mut`).
                for (_, record) in inner.sessions.matching_mut(|record| {
                    record
                        .engram
                        .work_binding
                        .as_ref()
                        .is_some_and(|binding| binding.work_id == work)
                }) {
                    record.engram.set_pending_retained_history_repair_line(format!(
                        "{ENGRAM_RETAINED_HISTORY_REPAIR_LINE_PREFIX} {}. Source, test and evaluation evidence remain withheld; current absence cannot erase unexplained historical naming.",
                        reason.as_deref().unwrap_or("the original canonical association is unavailable")),
                        &store, &work);
                }
            }
            let mut runs = inner
                .engram_work_naming_history
                .iter()
                .filter(|history| {
                    history.store == store
                        && engram_authority_work_unresolved(&inner, &store, &history.work_id)
                })
                .filter_map(|history| {
                    history
                        .unresolved_runs
                        .first()
                        .cloned()
                        .or_else(|| {
                            inner
                                .engram_named_root_journal
                                .iter()
                                .find(|journal| {
                                    journal.store == store
                                        && engram_journal_names_work(journal, &history.work_id)
                                        && journal.requires_reconciliation()
                                })
                                .and_then(|journal| journal.read_binding.clone())
                        })
                        .or_else(|| {
                            history
                                .transition
                                .as_ref()
                                .filter(|owner| owner.phase != EngramAuthorityPhase::Published)
                                .map(|owner| owner.binding.clone())
                        })
                })
                .collect::<Vec<_>>();
            // Settled naming receipts are still lifecycle read associations.
            // Focus changes do not make the original binding disappear.
            let mut retained = inner
                .engram_work_source_roots
                .iter()
                .filter(|root| root.store == store)
                .filter(|root| !engram_named_root_current_binding(&inner, root))
                .filter_map(|root| {
                    engram_root_journal(&inner.engram_named_root_journal, &store, &root.claim_id)
                        .filter(|journal| journal.pending.is_none())
                        .and_then(|journal| journal.read_binding.clone())
                        .filter(|binding| {
                            binding.work_id == root.work_id && binding.claim_id == root.claim_id
                        })
                        .map(|binding| (root.named_at.clone(), binding))
                })
                .collect::<Vec<_>>();
            retained.sort_by(|a, b| a.0.cmp(&b.0));
            let mut root_runs = Vec::new();
            for (_, binding) in retained {
                root_runs.push(binding.clone());
                if !runs
                    .iter()
                    .any(|current| engram_same_recovery_run(current, &binding))
                {
                    runs.push(binding);
                }
            }
            // A retired run is never read again: it would only re-prepare an
            // owner with nothing to answer. The binding of an unpublished
            // transition stays, so an interrupted publication completes.
            runs.retain(|binding| {
                !inner.engram_work_naming_history.iter().any(|history| {
                    history.store == store
                        && history.work_id == binding.work_id
                        && history.run_is_retired(binding)
                        && !history.transition.as_ref().is_some_and(|owner| {
                            owner.phase != EngramAuthorityPhase::Published
                                && engram_same_recovery_run(&owner.binding, binding)
                        })
                })
            });
            if !runs.is_empty() {
                let offset = inner
                    .engram_authority_read_cursor
                    .get(&store)
                    .map_or(0, |last| {
                        runs.iter()
                            .position(|binding| binding.claim_id == *last)
                            .map_or(0, |index| (index + 1) % runs.len())
                    });
                runs.rotate_left(offset);
            }
            if let Some(preferred) = preferred {
                // Stable: the rest keep their fair rotation behind it.
                runs.sort_by_key(|binding| binding.work_id != preferred);
            }
            if let Some(remaining) = remaining_work {
                runs.retain(|binding| remaining.contains(&binding.work_id));
            }
            runs.truncate(8);
            (store, runs, root_runs)
        };
        let mut attempted = BTreeSet::new();
        for binding in runs {
            let left = deadline.saturating_duration_since(clock.now());
            if left.is_zero() {
                break;
            }
            let operation_deadline = clock.now() + ENGRAM_MIN_CALL_TIMEOUT;
            attempted.insert(binding.work_id.clone());
            self.inner
                .lock()
                .expect("state mutex poisoned")
                .engram_authority_read_cursor
                .insert(store.clone(), binding.claim_id.clone());
            // An interrupted publication is finished by itself. A new owner
            // would retain the run again, so a read left unanswered would
            // re-withhold a work that had only to publish.
            if self
                .recover_engram_authority_candidate_until(
                    &store,
                    &binding.work_id,
                    operation_deadline,
                )
                .is_err()
            {
                continue;
            }
            // Whether the work is settled is judged now, not when the pass began:
            // an earlier run of this pass may have settled it. A settled work has
            // nothing owed but a retained root's lifecycle read, and until that
            // learns something the root keeps the authority it has. The read
            // leaves budget to act on what it learned.
            let (settled, retired) = {
                let inner = self.inner.lock().expect("state mutex poisoned");
                (
                    !engram_authority_work_unresolved(&inner, &store, &binding.work_id),
                    engram_run_retired(&inner.engram_work_naming_history, &store, &binding),
                )
            };
            if settled {
                let read_deadline = operation_deadline;
                if retired
                    || !root_runs
                        .iter()
                        .any(|root| engram_same_recovery_run(root, &binding))
                    || self.engram_settled_root_read_learns_nothing(
                        session_id,
                        &store,
                        &binding,
                        read_deadline,
                    )
                {
                    continue;
                }
            }
            if let Ok(owner) =
                self.prepare_engram_authority_until(&store, &binding, operation_deadline)
            {
                let _ = self.recover_engram_authority_batch_admitting_until(
                    &store,
                    &owner,
                    operation_deadline,
                    Some(deadline),
                    true,
                    None,
                );
                // Publish what this bounded pass actually read. The general
                // publication helper would start another recovery batch.
                let _ =
                    self.publish_engram_authority_image_until(&store, &owner, operation_deadline);
            }
        }
        attempted
    }

    /// Reads a settled root's run before anything touches its work's authority:
    /// preparing an owner takes the work out of Published, so one that couldn't
    /// finish within this pass's budget would withhold another session's evidence
    /// over a read with nothing to settle. Whatever would retire the root (the
    /// retirement rules themselves decide), an answer that contradicts acknowledged
    /// history (the checks learning it would make, run on a copy), a refusal, typed
    /// or in an older build's words, or a sign of a damaged store goes on to the
    /// owner that settles it. An unanswered read leaves everything as it is, for a
    /// later pass to read.
    fn engram_settled_root_read_learns_nothing(
        &self,
        session_id: &str,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> bool {
        let (target, root) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            (
                Self::engram_source_root_target_locked(&inner, session_id)
                    .ok()
                    .flatten(),
                engram_work_source_root_for_claim(
                    &inner.engram_work_source_roots,
                    store,
                    &binding.work_id,
                    &binding.claim_id,
                )
                .cloned(),
            )
        };
        let (Some(target), Some(root)) = (target, root) else {
            return true;
        };
        let read = self.read_engram_authority_fact_classified_until(&target, binding, deadline);
        self.engram_root_read_learns_nothing(&root, binding, &read)
    }

    /// What a read of `root`'s run shows: whether anything is left to settle.
    pub(crate) fn engram_root_read_learns_nothing(
        &self,
        root: &EngramWorkSourceRoot,
        binding: &EngramControlWorkBinding,
        read: &Result<EngramNamedRootReadResponse, EngramAuthorityReadFailure>,
    ) -> bool {
        match read {
            Ok(read) => {
                let still_bound = matches!(&read.named_root,
                    EngramNamedRootState::Bound { workspace_id, generation, named_at }
                        if *workspace_id == root.root
                            && u64::try_from(*generation).ok() == Some(root.generation)
                            && engram_named_at_matches(named_at, &root.named_at));
                let inner = self.inner.lock().expect("state mutex poisoned");
                let history_agrees = inner
                    .engram_work_naming_history
                    .iter()
                    .find(|history| {
                        history.store == root.store && history.work_id == binding.work_id
                    })
                    .is_some_and(|history| {
                        history
                            .proofs
                            .iter()
                            .any(|proof| engram_same_recovery_run(&proof.binding, binding))
                            && engram_proof_keeps_acknowledged_history(history, binding, read)
                                .is_ok()
                            && engram_learn_canonical_history(&mut history.clone(), read).is_ok()
                    });
                still_bound
                    && history_agrees
                    && !matches!(read.run.state.as_str(), "completed" | "cancelled")
                    && read
                        .latest_event
                        .as_ref()
                        .is_none_or(|event| event.kind != EngramNamedRootKind::Ended)
                    && engram_root_retirement_reason(root, read).is_none()
                    && engram_root_claim_retirement_reason(
                        root,
                        read,
                        chrono::Utc::now(),
                        engram_named_root_session_present(&inner, &root.named_by_session),
                        engram_named_root_claim_holder(&inner, root).is_some()
                            || inner
                                .quarantined_persisted_session_ids
                                .contains(&root.named_by_session),
                    )
                    .is_none()
            }
            Err(
                EngramAuthorityReadFailure::Refused(..) | EngramAuthorityReadFailure::Damaged(_),
            ) => false,
            Err(EngramAuthorityReadFailure::Source(error)) => {
                !engram_named_root_read_refusal_closes_claim(&error.message)
            }
            Err(EngramAuthorityReadFailure::AdmissionInvalid(_)) => true,
        }
    }

    /// Authority callers must never use the generic synchronous persistence
    /// fallback under StateInner. The enclosing owner supplies durability.
    pub(crate) fn commit_engram_root_locked(&self, inner: &mut StateInner) -> anyhow::Result<u64> {
        inner.revision = inner
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("state revision exhausted"))?;
        let _ = self.persist_tx.send(PersistRequest::Delta);
        self.publish_state_locked(inner);
        Ok(inner.revision)
    }

    #[cfg(test)]
    pub(crate) fn read_engram_authority_fact(
        &self,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        budget: Duration,
    ) -> Result<EngramNamedRootReadResponse, ApiError> {
        let clock = self.engram_budget_clock();
        self.read_engram_authority_fact_until(target, binding, clock.now() + budget)
    }

    pub(crate) fn read_engram_authority_fact_until(
        &self,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<EngramNamedRootReadResponse, ApiError> {
        self.read_engram_authority_fact_classified_until(target, binding, deadline)
            .map_err(EngramAuthorityReadFailure::into_api)
    }

    /// A planning restore can recreate the work with a new run at an older
    /// ordinal. Before sending a bind, require a definitive read of the old
    /// frontier's run from the very store that returned the new run.
    pub(crate) fn reconcile_naming_run_ordinal_until(
        &self,
        target: &EngramBindingTarget,
        guard: &EngramAcknowledgedRootGuard,
        current: &EngramNamedRootReadResponse,
        deadline: std::time::Instant,
    ) -> Result<(), ApiError> {
        let store = &guard.store;
        let work = &guard.owner.binding.work_id;
        let (original, previous) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let Some((history, frontier)) = inner
                .engram_work_naming_history
                .iter()
                .find(|history| &history.store == store && &history.work_id == work)
                .and_then(|history| {
                    history
                        .conflicting_run_ordinal(current)
                        .map(|frontier| (history, frontier))
                })
            else {
                return Ok(());
            };
            if !guard.still_withholding(&inner) {
                return Err(ApiError::conflict(
                    "the canonical naming owner changed before binding; retry naming",
                ));
            }
            let previous = history
                .proofs
                .iter()
                .find(|proof| {
                    proof.binding.run_id == frontier.run_id
                        && proof.binding.claim_id == frontier.claim_id
                        && proof.read.run.generation == frontier.run_generation
                })
                .ok_or_else(|| {
                    ApiError::conflict(
                        "Engram returned a conflicting run ordinal, but TermAl has no retained association to verify the earlier run. Nothing was named; recover the earlier naming history before retrying.",
                    )
                })?;
            (
                EngramAuthorityImage::capture(&inner, store, work)?,
                previous.binding.clone(),
            )
        };
        let refusal = match self
            .read_engram_authority_fact_classified_until(target, &previous, deadline)
        {
            Err(EngramAuthorityReadFailure::Refused(
                EngramNamedRootReadRefusal::RunUnknown,
                error,
            )) => error,
            Ok(_) => {
                return Err(ApiError::conflict(format!(
                    "Engram returned a conflicting run ordinal for work {work}: earlier run {} still exists. Nothing was named; verify the Engram run history before retrying.",
                    previous.run_id,
                )));
            }
            Err(error) => {
                return Err(ApiError::conflict(format!(
                    "Engram returned a conflicting run ordinal for work {work}: the earlier run's absence is unconfirmed ({}). Nothing was named; resolve the canonical read before retrying.",
                    error.into_api().message,
                )));
            }
        };
        let image = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let reader_current =
                Self::engram_source_root_target_locked(&inner, &target.connection.session_id)
                    .ok()
                    .flatten()
                    .is_some_and(|reader| {
                        reader.connection == guard.connection
                            && reader.settings.same_work_service_settings(&guard.settings)
                            && reader.work_binding == target.work_binding
                            && reader.runtime_snapshot == guard.runtime
                    });
            if !reader_current || !original.still_owned(&inner) {
                return Err(ApiError::conflict(
                    "the store, session or naming history changed during the ordinal check; retry naming",
                ));
            }
            if engram_recovery_run_held_locked(&inner, &previous)
                || !engram_refused_run_journals_settle_locked(&inner, store, &previous, &[])
            {
                return Err(ApiError::conflict(format!(
                    "Engram no longer has earlier run {}, but TermAl still retains a session binding or an unsettled root intent for it. Nothing was named; settle that custody before retrying.",
                    previous.run_id,
                )));
            }
            let history = inner
                .engram_work_naming_history
                .find_mut(|history| &history.store == store && &history.work_id == work)
                .expect("checked authority history");
            history.revision = history
                .revision
                .checked_add(1)
                .ok_or_else(|| ApiError::internal("named-root history revision exhausted"))?;
            // Preserve the canonical receipts, proof, and generation floor.
            // Only the ordinal frontier belongs to the removed execution.
            history.frontier = None;
            history.retire_recovery_run(
                &previous,
                EngramNamedRootReadRefusal::RunUnknown,
                store,
                &refusal.message,
            );
            engram_settle_refused_run_journals_locked(
                &mut inner,
                store,
                &previous,
                EngramNamedRootReadRefusal::RunUnknown,
                &target.connection.session_id,
            );
            EngramAuthorityImage::capture(&inner, store, work)?
        };
        self.confirm_engram_authority_image_until(&image, deadline)
    }

    pub(crate) fn ensure_naming_run_ordinal_current_locked(
        inner: &StateInner,
        store: &EngramAuthorityStoreKey,
        read: &EngramNamedRootReadResponse,
    ) -> Result<(), ApiError> {
        if inner.engram_work_naming_history.iter().any(|history| {
            &history.store == store
                && history.work_id == read.work_id
                && history.conflicting_run_ordinal(read).is_some()
        }) {
            return Err(ApiError::conflict(
                "a conflicting run ordinal appeared before the named-root binding; nothing was named. Retry the naming against the current history.",
            ));
        }
        Ok(())
    }

    pub(crate) fn read_engram_authority_fact_classified_until(
        &self,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<EngramNamedRootReadResponse, EngramAuthorityReadFailure> {
        let read = self.read_engram_authority_proof_classified_until(target, binding, deadline)?;
        let store = target
            .settings
            .authority_store_key
            .as_ref()
            .expect("validated authority store");
        self.revalidate_test_run_lifecycle(store, binding, &read);
        Ok(read)
    }

    /// Verify canonical authority without refreshing retained test evidence.
    pub(crate) fn read_engram_authority_proof_until(
        &self,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<EngramNamedRootReadResponse, ApiError> {
        self.read_engram_authority_proof_classified_until(target, binding, deadline)
            .map_err(EngramAuthorityReadFailure::into_api)
    }

    pub(crate) fn read_engram_naming_fact_until(
        &self,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        read: EngramNamingRead,
        deadline: std::time::Instant,
    ) -> Result<EngramNamedRootReadResponse, ApiError> {
        match read {
            EngramNamingRead::RefreshLifecycle => {
                self.read_engram_authority_fact_until(target, binding, deadline)
            }
            EngramNamingRead::ProofOnly => {
                self.read_engram_authority_proof_until(target, binding, deadline)
            }
        }
    }

    fn read_engram_authority_proof_classified_until(
        &self,
        target: &EngramBindingTarget,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<EngramNamedRootReadResponse, EngramAuthorityReadFailure> {
        let clock = self.engram_budget_clock();
        let store = target
            .settings
            .authority_store_key
            .as_ref()
            .ok_or_else(|| {
                EngramAuthorityReadFailure::AdmissionInvalid(EngramTransportError::local_state(
                    "named-root reader has no authority store",
                ))
            })?;
        self.validate_engram_authority_reader(target, store)
            .map_err(|error| {
                EngramAuthorityReadFailure::AdmissionInvalid(EngramTransportError::local_state(
                    error.message,
                ))
            })?;
        let budget = deadline.saturating_duration_since(clock.now());
        if budget.is_zero() {
            return Err(EngramAuthorityReadFailure::Source(ApiError::conflict(
                "named-root canonical read budget was spent; authority remains withheld",
            )));
        }
        let read = target
            .adapter
            .request(
                &target.connection,
                &EngramControlRequest::NamedRootRead {
                    run_id: binding.run_id.clone(),
                    claim_id: binding.claim_id.clone(),
                },
                budget.min(target.settings.call_timeout()),
            )
            .map_err(|error| {
                let source = ApiError::bad_gateway(format!(
                    "named-root canonical read is unconfirmed: {error}"
                ));
                if let Some(refusal) = engram_named_root_read_refusal(&error) {
                    EngramAuthorityReadFailure::Refused(refusal, source)
                } else if engram_transport_error_shows_store_damage(&error) {
                    EngramAuthorityReadFailure::Damaged(source)
                } else {
                    EngramAuthorityReadFailure::Source(source)
                }
            })
            .and_then(|reply| {
                // An answer that does not decode is a malformed canonical reply.
                parse_engram_result::<EngramNamedRootReadResponse>(reply).map_err(|error| {
                    EngramAuthorityReadFailure::Damaged(ApiError::bad_gateway(format!(
                        "named-root canonical read is unconfirmed: {error}"
                    )))
                })
            })?;
        #[cfg(test)]
        if let Some(hook) =
            TEST_ENGRAM_DURING_ROOT_LIFECYCLE_READ.with(|hook| hook.borrow_mut().take())
        {
            hook();
        }
        read.validate_authority(store, binding).map_err(|error| {
            if read.named_root == EngramNamedRootState::Unknown
                && error.message == ENGRAM_NAMED_ROOT_STATE_CONTRADICTS_HISTORY
            {
                EngramAuthorityReadFailure::Source(error)
            } else {
                EngramAuthorityReadFailure::Damaged(error)
            }
        })?;
        self.validate_engram_authority_reader(target, store)
            .map_err(|error| {
                EngramAuthorityReadFailure::AdmissionInvalid(EngramTransportError::local_state(
                    error.message,
                ))
            })?;
        Ok(read)
    }

    fn validate_engram_authority_reader(
        &self,
        target: &EngramBindingTarget,
        store: &EngramAuthorityStoreKey,
    ) -> Result<(), ApiError> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let current = Self::engram_source_root_target_locked(&inner, &target.connection.session_id)
            .ok()
            .flatten()
            .ok_or_else(|| ApiError::conflict("named-root reader authority disappeared"))?;
        if current.connection != target.connection
            || current.settings.authority_store_key.as_ref() != Some(store)
        {
            return Err(ApiError::conflict(
                "named-root canonical read belongs to an earlier authority connection",
            ));
        }
        Ok(())
    }

    /// Install the withholding obligation before authority-changing I/O.
    /// Persistence uncertainty retains it; it never revives the old image.
    #[cfg(test)]
    pub(crate) fn prepare_engram_authority(
        &self,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
        budget: Duration,
    ) -> Result<EngramAuthorityTransition, ApiError> {
        let clock = self.engram_budget_clock();
        self.prepare_engram_authority_until(store, binding, clock.now() + budget)
    }

    pub(crate) fn prepare_engram_authority_until(
        &self,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
    ) -> Result<EngramAuthorityTransition, ApiError> {
        self.recover_engram_authority_candidate_until(store, &binding.work_id, deadline)?;
        let image = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            self.prepare_engram_authority_image_locked(&mut inner, store, binding)?
        };
        self.confirm_engram_authority_image_until(&image, deadline)?;
        Ok(image.history.transition.expect("prepared owner"))
    }

    /// Prepare the authority image for `binding` as a naming does, before it
    /// has sent anything. Another owner (such as the automatic reclamation
    /// pass) may replace the work's image before this one is acknowledged.
    /// While `unchanged` still holds for the state, a fresh image is prepared,
    /// at most `ENGRAM_NAMING_SUPERSEDED_RETRIES` times and within `deadline`,
    /// instead of refusing a naming whose binding never changed. Any other
    /// refusal is returned as is. A supersession that ends the attempts is
    /// refused with what the caller can do: once `unchanged` fails, retrying
    /// the same request cannot help; once the retries or the budget are spent
    /// with the binding unchanged, the identical request can be retried.
    pub(crate) fn prepare_engram_authority_retrying_supersession_until(
        &self,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
        deadline: std::time::Instant,
        unchanged: impl Fn(&StateInner) -> bool,
    ) -> Result<EngramAuthorityTransition, ApiError> {
        self.retry_engram_naming_supersession_until(
            deadline,
            unchanged,
            "nothing was named",
            || self.prepare_engram_authority_until(store, binding, deadline),
        )
    }

    fn retry_engram_naming_supersession_until<T>(
        &self,
        deadline: std::time::Instant,
        unchanged: impl Fn(&StateInner) -> bool,
        progress: &str,
        mut attempt: impl FnMut() -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let clock = self.engram_budget_clock();
        let mut retries = 0;
        loop {
            let error = match attempt() {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            if error.status != StatusCode::CONFLICT
                || !matches!(
                    error.message.as_str(),
                    ENGRAM_AUTHORITY_IMAGE_SUPERSEDED_ERROR
                        | ENGRAM_AUTHORITY_RESPONSE_SUPERSEDED_ERROR
                )
            {
                return Err(error);
            }
            let cause = error.message;
            if !unchanged(&self.inner.lock().expect("state mutex poisoned")) {
                return Err(ApiError::conflict(format!(
                    "{cause}, and this naming's claim or work \
                     binding changed while it waited, so retrying the same request cannot help: \
                     {progress}; read the claim again and name the root under the \
                     current claim"
                )));
            }
            if retries >= ENGRAM_NAMING_SUPERSEDED_RETRIES || clock.now() >= deadline {
                return Err(ApiError::conflict(format!(
                    "{cause} at each of {} attempts within this \
                     naming's budget: {progress}, and its claim and work binding are \
                     unchanged, so the identical naming request can be retried",
                    retries + 1
                )));
            }
            retries += 1;
        }
    }

    /// Naming alone may refresh a superseded local owner. The requested run
    /// comes from the validated held claim or immutable event journal; it need
    /// not be the caller's focus. Retain the exact caller binding, connection,
    /// runtime, selection and journal, re-read the same
    /// canonical fact under a newly acknowledged owner, and keep the lock on
    /// success so selection installation cannot race another owner again.
    /// No producer transition is sent by this recovery.
    pub(crate) fn learn_engram_naming_authority_until<'a>(
        &'a self,
        target: &EngramBindingTarget,
        reader: &EngramBindingTarget,
        naming_binding: &EngramControlWorkBinding,
        owner: &EngramAuthorityTransition,
        proof: &EngramNamedRootReadResponse,
        captured: Option<EngramNamingReadContext>,
        read: EngramNamingRead,
        deadline: std::time::Instant,
    ) -> Result<
        (
            StateMutexGuard<'a, StateInner>,
            EngramAuthorityTransition,
            EngramNamedRootReadResponse,
        ),
        ApiError,
    > {
        let store = target
            .settings
            .authority_store_key
            .as_ref()
            .ok_or_else(|| ApiError::conflict("naming authority store disappeared"))?;
        if reader.settings.authority_store_key.as_ref() != Some(store) {
            return Err(ApiError::conflict(
                "naming canonical reader belongs to another authority store",
            ));
        }
        let binding = &owner.binding;
        if !engram_same_recovery_run(binding, naming_binding) {
            return Err(ApiError::conflict(
                "naming recovery requires its requested association to name the original run",
            ));
        }
        let live_binding = target.work_binding.as_ref().ok_or_else(|| {
            ApiError::conflict("naming recovery requires its captured live association")
        })?;
        let EngramNamingReadContext { selection, journal } = captured.unwrap_or_else(|| {
            let inner = self.inner.lock().expect("state mutex poisoned");
            EngramNamingReadContext::capture(&inner, store, binding)
        });
        let unchanged = |inner: &StateInner| {
            Self::engram_source_root_target_locked(inner, &target.connection.session_id)
                .ok().flatten().is_some_and(|current| {
                    current.connection == target.connection
                        && current.settings.same_work_service_settings(&target.settings)
                        && current.work_binding.as_ref() == Some(live_binding)
                })
                && inner.find_session_index(&target.connection.session_id).is_some_and(|index| {
                    Self::engram_root_runtime_is_current(&inner.sessions[index], &target.runtime_snapshot)
                })
                // An immutable event can retain another live reporter. Its
                // connection reads the original run, but its current work
                // association does not own the caller's naming request.
                && Self::engram_source_root_target_locked(inner, &reader.connection.session_id)
                    .ok().flatten().is_some_and(|current| {
                        current.connection == reader.connection
                            && current.settings.same_work_service_settings(&reader.settings)
                    })
                && inner.find_session_index(&reader.connection.session_id).is_some_and(|index| {
                    Self::engram_root_runtime_is_current(&inner.sessions[index], &reader.runtime_snapshot)
                })
                && engram_work_source_root_for_work(&inner.engram_work_source_roots, store, &binding.work_id) == selection.as_ref()
                && engram_root_journal(&inner.engram_named_root_journal, store, &binding.claim_id) == journal.as_ref()
        };
        let mut first = true;
        self.retry_engram_naming_supersession_until(
            deadline, &unchanged, "the exact transition or local selection may already be retained",
            || {
                let (owner, current_proof) = if first {
                    first = false;
                    (owner.clone(), proof.clone())
                } else {
                    if !unchanged(&self.inner.lock().expect("state mutex poisoned")) {
                        return Err(ApiError::conflict("naming authority changed before canonical recovery; the retained transition needs reconciliation"));
                    }
                    let owner = self.prepare_engram_authority_until(store, binding, deadline)?;
                    let current = self.read_engram_naming_fact_until(reader, binding, read, deadline)?;
                    if current != *proof {
                        return Err(ApiError::conflict("naming canonical proof changed during owner recovery; the retained transition needs reconciliation"));
                    }
                    (owner, current)
                };
                #[cfg(test)]
                self.test_engram_authority_ack_boundary("before_naming_learning_lock");
                let mut inner = self.inner.lock().expect("state mutex poisoned");
                if !unchanged(&inner) {
                    return Err(ApiError::conflict("naming authority changed during canonical recovery; the retained transition needs reconciliation"));
                }
                Self::learn_engram_authority_locked(&mut inner, store, &owner, &current_proof)?;
                Ok((inner, owner, current_proof))
            },
        )
    }

    pub(crate) fn recover_engram_authority_candidate_until(
        &self,
        store: &EngramAuthorityStoreKey,
        work_id: &str,
        deadline: std::time::Instant,
    ) -> Result<bool, ApiError> {
        let clock = self.engram_budget_clock();
        let recovery = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            self.discard_interrupted_exact_named_root_recovery_locked(&mut inner, store, work_id)?;
            inner
                .engram_work_naming_history
                .iter()
                .find(|history| &history.store == store && history.work_id == work_id)
                .and_then(|history| history.transition.as_ref())
                .filter(|transition| transition.phase == EngramAuthorityPhase::Candidate)
                .map(|_| EngramAuthorityImage::capture(&inner, store, work_id))
                .transpose()?
        };
        if let Some(image) = recovery {
            self.confirm_engram_authority_image_until(&image, deadline)?;
            #[cfg(test)]
            self.test_engram_authority_ack_boundary("before_recovery_publication");
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            if !image.still_owned(&inner) {
                return Err(ApiError::conflict("recovery candidate was superseded"));
            }
            if clock.now() >= deadline {
                return Err(ApiError::conflict(
                    "named-root recovery publication exceeded its operation budget",
                ));
            }
            inner
                .engram_work_naming_history
                .find_mut(|history| &history.store == store && history.work_id == work_id)
                .expect("acknowledged recovery history")
                .transition
                .as_mut()
                .expect("acknowledged recovery owner")
                .phase = EngramAuthorityPhase::Published;
            let retirements = engram_publish_root_retirements_locked(&mut inner, store, work_id);
            drop(inner);
            for line in &retirements {
                engram_root_reclamation_emit(self, line);
            }
            let _ = self.persist_tx.send(PersistRequest::Delta);
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn prepare_engram_authority_image_locked(
        &self,
        inner: &mut StateInner,
        store: &EngramAuthorityStoreKey,
        binding: &EngramControlWorkBinding,
    ) -> Result<EngramAuthorityImage, ApiError> {
        let index = match inner
            .engram_work_naming_history
            .iter()
            .position(|history| &history.store == store && history.work_id == binding.work_id)
        {
            Some(index) => index,
            None => {
                inner
                    .engram_work_naming_history
                    .push(EngramWorkNamingHistory {
                        store: store.clone(),
                        work_id: binding.work_id.clone(),
                        acknowledged_root_binding: None,
                        revision: 0,
                        known_generation: 0,
                        epoch: 0,
                        frontier: None,
                        owner_version: 0,
                        transition: None,
                        unresolved_runs: Vec::new(),
                        retired_runs: Vec::new(),
                        proofs: Vec::new(),
                        retirements: Vec::new(),
                        recovery_reason: None,
                    });
                inner.engram_work_naming_history.len() - 1
            }
        };
        let journal_runs = inner
            .engram_named_root_journal
            .iter()
            .filter(|journal| {
                &journal.store == store
                    && engram_journal_names_work(journal, &binding.work_id)
                    && journal.requires_reconciliation()
            })
            .filter_map(|journal| journal.read_binding.clone())
            .collect::<Vec<_>>();
        let history = &mut inner.engram_work_naming_history[index];
        if history
            .transition
            .as_ref()
            .is_some_and(|owner| owner.phase == EngramAuthorityPhase::ExactRecovery)
        {
            return Err(ApiError::conflict(
                "exact named-root recovery still owns the unpublished selection",
            ));
        }
        for retained in journal_runs {
            engram_discover_recovery_run(history, &retained);
        }
        if let Some(previous) = history
            .transition
            .as_ref()
            .filter(|previous| previous.phase != EngramAuthorityPhase::Published)
            .map(|previous| previous.binding.clone())
        {
            engram_discover_recovery_run(history, &previous);
        }
        engram_discover_recovery_run(history, binding);
        // Only a run left to read explains the wait. An owner of a retired
        // run reads nothing, so it must not leave a reason nothing clears.
        if !history.unresolved_runs.is_empty() {
            history.recovery_reason.get_or_insert_with(|| {
                "canonical naming history for a retained run still needs an acknowledged read"
                    .to_owned()
            });
        }
        history.owner_version = history
            .owner_version
            .checked_add(1)
            .ok_or_else(|| ApiError::internal("named-root owner version exhausted"))?;
        history.transition = Some(EngramAuthorityTransition {
            id: Uuid::new_v4().to_string(),
            version: history.owner_version,
            binding: binding.clone(),
            phase: EngramAuthorityPhase::Prepared,
        });
        EngramAuthorityImage::capture(inner, store, &binding.work_id)
    }

    pub(crate) fn confirm_engram_authority_image_until(
        &self,
        image: &EngramAuthorityImage,
        deadline: std::time::Instant,
    ) -> Result<(), ApiError> {
        let clock = self.engram_budget_clock();
        let budget = deadline.saturating_duration_since(clock.now());
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::EngramWorkAuthority(Box::new(image.clone())),
            deadline,
            clock.clone(),
        );
        if self
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok()
        {
            let outcome = waiter
                .wait_until(deadline)
                .unwrap_or(Err(PersistFenceError::Deadline));
            match outcome {
                Ok(()) => {}
                Err(PersistFenceError::Superseded) => {
                    return Err(ApiError::conflict(ENGRAM_AUTHORITY_IMAGE_SUPERSEDED_ERROR));
                }
                Err(PersistFenceError::Deadline) => {
                    // Say where the writer's time went and whether waiting
                    // longer could have helped, instead of a bare Deadline.
                    // The budget is spent: look at ownership only if the
                    // state is free now, never by waiting for it.
                    let ownership = match self.inner.try_lock_now() {
                        Some(inner) if image.still_owned(&inner) => "still owned",
                        Some(_) => "no longer current",
                        None => "unknown (state busy)",
                    };
                    return Err(ApiError::enqueued_durability_deadline(
                        format!(
                            "named-root authority persistence is unconfirmed (Deadline) while {}; \
                         the authority image is {ownership}; recovery remains withheld",
                            waiter.progress().describe(),
                        ),
                        image.durability_identity(),
                    ));
                }
                Err(error) => {
                    return Err(ApiError::internal(format!(
                        "named-root authority persistence is unconfirmed ({error:?}); recovery remains withheld"
                    )));
                }
            }
        } else {
            // Production authority cannot settle through a stopped writer.
            // Manually constructed test states use the same SQLite delta
            // writer off-lock; they never stand in for connected-writer proof.
            if !engram_authority_manual_writer_allowed() {
                return Err(ApiError::internal(
                    "named-root authority writer stopped; recovery remains withheld",
                ));
            }
            #[cfg(test)]
            {
                self.test_engram_authority_ack_boundary("before_delta");
                // Sparse capture may omit this already committed image. Use
                // the same committed proof as the connected writer's fence.
                let target = PersistFenceTarget::EngramWorkAuthority(Box::new(image.clone()));
                let committed = self
                    .engram_authority_manual_write(|connection| {
                        target
                            .is_already_durable(connection)
                            .context("authority read-back failed")
                    })
                    .map_err(|error| {
                        ApiError::internal(format!(
                            "named-root authority persistence is unconfirmed: {error:#}"
                        ))
                    })?;
                if !committed {
                    return Err(ApiError::conflict(
                        "named-root authority image was superseded",
                    ));
                }
            }
        }
        #[cfg(test)]
        self.test_engram_authority_ack_boundary("before_owner_check");
        let inner = self.inner.lock().expect("state mutex poisoned");
        if !image.still_owned(&inner) {
            return Err(ApiError::conflict(ENGRAM_AUTHORITY_IMAGE_SUPERSEDED_ERROR));
        }
        if clock.now() >= deadline {
            return Err(ApiError::conflict(format!(
                "named-root acknowledgement exceeded its remaining {} ms authority budget",
                budget.as_millis()
            )));
        }
        Ok(())
    }

    /// Candidates stay guarded until this exact work image commits. The guard
    /// on disk may redundantly survive the acknowledgement; restoration must
    /// recover that candidate rather than treating it as published.
    #[cfg(test)]
    pub(crate) fn publish_engram_authority(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        budget: Duration,
    ) -> Result<(), ApiError> {
        let clock = self.engram_budget_clock();
        self.publish_engram_authority_until(store, owner, clock.now() + budget)
    }

    pub(crate) fn publish_engram_authority_until(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
    ) -> Result<(), ApiError> {
        self.recover_engram_authority_batch_until(store, owner, deadline, false, None)?;
        self.publish_engram_authority_image_until(store, owner, deadline)
    }

    /// Publish the already-read complete image without spending another read
    /// from a bounded maintenance pass. Unresolved facts remain guarded.
    pub(crate) fn publish_engram_authority_image_until(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
    ) -> Result<(), ApiError> {
        self.publish_engram_authority_image_with_result_until(store, owner, deadline, |_| ())
    }

    /// Capture the publication's resulting state under its final ownership
    /// lock, rather than adopting a possibly newer image after returning.
    pub(crate) fn publish_engram_authority_image_with_result_until<T>(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
        published: impl FnOnce(&StateInner) -> T,
    ) -> Result<T, ApiError> {
        self.publish_engram_authority_image_checked_until(store, owner, deadline, None, published)
    }

    pub(crate) fn publish_engram_exact_recovery_until(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
        target: &EngramBindingTarget,
        revalidate: impl Fn() -> Result<(), ApiError>,
    ) -> Result<(), ApiError> {
        self.publish_engram_authority_image_checked_until(
            store,
            owner,
            deadline,
            Some(EngramExactRecoveryPublication {
                target,
                revalidate: &revalidate,
            }),
            |_| (),
        )
    }

    fn publish_engram_authority_image_checked_until<T>(
        &self,
        store: &EngramAuthorityStoreKey,
        owner: &EngramAuthorityTransition,
        deadline: std::time::Instant,
        exact: Option<EngramExactRecoveryPublication<'_>>,
        published: impl FnOnce(&StateInner) -> T,
    ) -> Result<T, ApiError> {
        let clock = self.engram_budget_clock();
        let image = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            engram_compact_root_journal(&mut inner);
            let pending_write = inner.engram_named_root_journal.iter().any(|journal| {
                &journal.store == store
                    && engram_journal_names_work(journal, &owner.binding.work_id)
                    && journal.requires_reconciliation()
            });
            let history = inner
                .engram_work_naming_history
                .find_mut(|history| {
                    &history.store == store && history.work_id == owner.binding.work_id
                })
                .ok_or_else(|| ApiError::conflict("named-root authority owner disappeared"))?;
            let current = history
                .transition
                .as_mut()
                .filter(|current| current.id == owner.id && current.version == owner.version)
                .ok_or_else(|| {
                    ApiError::conflict("named-root candidate belongs to an earlier owner")
                })?;
            if (current.phase == EngramAuthorityPhase::ExactRecovery) != exact.is_some() {
                return Err(ApiError::conflict(
                    "exact named-root recovery requires its own publication proof",
                ));
            }
            if exact.is_none() {
                current.phase = EngramAuthorityPhase::Candidate;
            }
            if pending_write && history.recovery_reason.is_none() {
                history.recovery_reason = Some("an exact naming intent still needs receipt replay or covering lifecycle recovery".to_owned());
            }
            EngramAuthorityImage::capture(&inner, store, &owner.binding.work_id)?
        };
        self.confirm_engram_authority_image_until(&image, deadline)?;
        #[cfg(test)]
        self.test_engram_authority_ack_boundary("before_publication");
        if let Some(exact) = &exact {
            (exact.revalidate)()?;
            #[cfg(test)]
            self.test_engram_authority_ack_boundary("after_exact_recovery_readback");
        }
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        if !image.still_owned(&inner) {
            return Err(ApiError::conflict(
                "named-root candidate changed after acknowledgement",
            ));
        }
        if clock.now() >= deadline {
            return Err(ApiError::conflict(
                "named-root publication exceeded its operation budget",
            ));
        }
        if let Some(exact) = &exact
            && !Self::engram_exact_recovery_binding_is_current_locked(
                &inner,
                exact.target,
                &owner.binding,
            )
        {
            return Err(ApiError::conflict(
                "named-root recovery authority changed before publication",
            ));
        }
        let history = inner
            .engram_work_naming_history
            .find_mut(|history| &history.store == store && history.work_id == owner.binding.work_id)
            .expect("acknowledged history");
        history
            .transition
            .as_mut()
            .expect("acknowledged transition")
            .phase = EngramAuthorityPhase::Published;
        let reason = history.recovery_reason.clone();
        let retirements =
            engram_publish_root_retirements_locked(&mut inner, store, &owner.binding.work_id);
        if engram_authority_work_unresolved(&inner, store, &owner.binding.work_id) {
            let line = format!(
                "[TermAl] Source-root authority recovery remains incomplete: {}. Source, test and evaluation evidence are withheld. Retry the original naming request or refresh authority. A local-only legacy selection can be named prospectively for a later turn; an unexplained historical association still requires repair before a fresh evaluation.",
                reason
                    .as_deref()
                    .unwrap_or("retained canonical history is unresolved")
            );
            // Detach only the rows written (`matching_mut`).
            for (_, record) in inner.sessions.matching_mut(|record| {
                record
                    .engram
                    .work_binding
                    .as_ref()
                    .is_some_and(|binding| binding.work_id == owner.binding.work_id)
                    || record
                        .engram
                        .observed_naming_identity()
                        .as_ref()
                        .is_some_and(|(active_store, work)| {
                            active_store == store && work == &owner.binding.work_id
                        })
            }) {
                record.engram.queue_source_root_notice(
                    EngramSourceRootNoticeKind::AuthorityRecovery {
                        store: store.clone(),
                        work_id: owner.binding.work_id.clone(),
                        line: line.clone(),
                    },
                );
            }
        }
        // Published is an already-acknowledged marker. Either durable side of
        // this optional cleanup is conservative; it removes no history proof.
        let result = published(&inner);
        drop(inner);
        for line in &retirements {
            engram_root_reclamation_emit(self, line);
        }
        if self.persist_tx.send(PersistRequest::Delta).is_err() {
            #[cfg(test)]
            {
                // Manual fixtures have no worker to drain optional cleanup.
                // Preserve their persisted marker without doing I/O under
                // StateInner. A failed cleanup retains the durable candidate.
                if !engram_authority_manual_writer_allowed() {
                    return Ok(result);
                }
                let _ = self.engram_authority_manual_write(|_| Ok(true));
            }
        }
        Ok(result)
    }
}
