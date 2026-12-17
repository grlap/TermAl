// Bounded resident cold-history layer, pinning rules, LRU eviction, off-lock
// consistent SQLite snapshot merge/validation/retry, and full-save cold-unit
// preservation for the five cold-history metadata fields.
//
// In Phase 1, production refresh eviction remains disabled behind existing
// accessors; this module provides the complete storage, residency, pinning,
// off-lock read/merge, and full-save mechanics ready for consumer cutover.

#![allow(dead_code)]

use super::extract::{
    COLD_HISTORY_FIELDS, ColdHistoryField, ColdHistoryIndexFamily, ColdHistoryMembership,
    ColdHistoryQuery, extract_unit_from_json, memberships_indicate_inherently_active,
};
use super::sqlite_index::{
    ColdHistoryIndexStatus, ColdHistoryRebuildPinHints, ColdHistoryRebuildReport,
    DEFAULT_COLD_HISTORY_PAGE_SIZE, RestoredActiveUnit, cold_history_index_status,
    ensure_cold_history_index_in_tx, page_field_keys, page_index_distinct_tuples,
    page_index_family_entries, page_index_keys, read_field_header_total, read_unit_by_pk,
    read_units_by_pks, restore_active_subset_from_current_index, stream_field_units,
};
use crate::persist::{
    PersistMetadataCollectionPatch, PersistMetadataCollectionPatches, PersistMetadataUnits,
    PersistMetadataVecTruncate, lock_sqlite_state_writer, metadata_unit_generation,
    open_sqlite_state_connection_unconfigured, open_sqlite_state_read_connection,
    sqlite_state_write_lock,
};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_OFF_LOCK_STALE_RETRIES: usize = 8;

/// Finite resident budget bounding settled rows AND their derived memberships
/// together across all five cold-history fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ColdHistoryBudget {
    pub(crate) max_settled_entries: usize,
    pub(crate) max_settled_bytes: usize,
    pub(crate) max_settled_memberships: usize,
    /// Rows larger than this bypass settled LRU retention immediately.
    pub(crate) max_single_row_bytes: usize,
}

impl ColdHistoryBudget {
    pub(crate) const fn new(
        max_settled_entries: usize,
        max_settled_bytes: usize,
        max_settled_memberships: usize,
    ) -> Self {
        Self {
            max_settled_entries,
            max_settled_bytes,
            max_settled_memberships,
            max_single_row_bytes: max_settled_bytes,
        }
    }

    pub(crate) const fn with_single_row_limit(mut self, max_single_row_bytes: usize) -> Self {
        self.max_single_row_bytes = max_single_row_bytes;
        self
    }

    pub(crate) fn is_oversized(&self, row: &ColdHistoryRow) -> bool {
        let total_bytes = row.total_resident_bytes();
        row.payload_bytes() > self.max_single_row_bytes
            || total_bytes > self.max_settled_bytes
            || row.memberships.len() > self.max_settled_memberships
            || self.max_settled_entries == 0
    }
}

/// Explicit pin categories that prevent a row from transitioning to settled
/// evictable residency. Terminal state alone is never sufficient while any pin
/// remains active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ColdHistoryPinKind {
    ActiveRun,
    PendingNative,
    PendingVerification,
    PendingPlainWriter,
    Wait,
    Monitor,
    UnresolvedAuthority,
    Dependency,
}

/// One resident row along with its canonical derived memberships and
/// content-derived inherent activity classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ColdHistoryRow {
    pub(crate) item_key: String,
    pub(crate) value_json: String,
    pub(crate) memberships: BTreeSet<ColdHistoryMembership>,
    pub(crate) inherently_active: bool,
}

impl ColdHistoryRow {
    pub(crate) fn from_unit_json(
        field: ColdHistoryField,
        item_key: String,
        value_json: String,
    ) -> Result<Self> {
        let extracted = extract_unit_from_json(field, &value_json)?;
        debug_assert_eq!(
            extracted.inherently_active,
            memberships_indicate_inherently_active(&extracted.memberships)
        );
        Ok(Self {
            item_key,
            value_json,
            memberships: extracted.memberships,
            inherently_active: extracted.inherently_active,
        })
    }

    pub(crate) fn from_restored_unit(unit: &RestoredActiveUnit) -> Self {
        let inherently_active = memberships_indicate_inherently_active(&unit.memberships);
        Self {
            item_key: unit.item_key.clone(),
            value_json: unit.value_json.clone(),
            memberships: unit.memberships.clone(),
            inherently_active,
        }
    }

    pub(crate) fn payload_bytes(&self) -> usize {
        self.item_key.len() + self.value_json.len()
    }

    pub(crate) fn membership_bytes(&self) -> usize {
        self.memberships
            .iter()
            .map(|membership| membership.estimated_bytes() + self.item_key.len())
            .sum()
    }

    pub(crate) fn total_resident_bytes(&self) -> usize {
        self.payload_bytes() + self.membership_bytes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ColdHistoryDirtyState {
    Upsert(ColdHistoryRow),
    Tombstone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ColdHistoryCommittedObservation {
    generation: u64,
    existed_durably: bool,
    captured_version: u64,
}

#[derive(Clone, Debug)]
struct ColdHistoryDirtyEntry {
    state: ColdHistoryDirtyState,
    version: u64,
    /// Every currently outstanding persist capture referencing this key,
    /// keyed by unique `capture_id -> (captured_dirty_version, is_upsert)`.
    /// Tracks overlapping captures across multiple versions as well as
    /// duplicate captures of the same version until every owner commits or
    /// aborts.
    inflight_captures: BTreeMap<u64, (u64, bool)>,
    /// Highest SQLite commit generation observed for this dirty key, carrying
    /// its durable existence and captured dirty version across staged updates,
    /// deletes, and reinserts until all outstanding captures resolve and the
    /// dirty entry settles (strictly bounded to O(dirty)).
    highest_committed: Option<ColdHistoryCommittedObservation>,
    existed_durably: bool,
}

impl ColdHistoryDirtyEntry {
    fn resident_bytes(&self, item_key: &str) -> usize {
        match &self.state {
            ColdHistoryDirtyState::Upsert(row) => row.total_resident_bytes(),
            ColdHistoryDirtyState::Tombstone => item_key.len(),
        }
    }

    fn membership_count(&self) -> usize {
        match &self.state {
            ColdHistoryDirtyState::Upsert(row) => row.memberships.len(),
            ColdHistoryDirtyState::Tombstone => 0,
        }
    }
}

/// Separated resident accounting across active/pinned, dirty/inflight,
/// bounded settled LRU, and transient page read buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColdHistoryResidencyCounts {
    pub(crate) active_entries: usize,
    pub(crate) active_bytes: usize,
    pub(crate) active_memberships: usize,
    pub(crate) dirty_entries: usize,
    pub(crate) dirty_tombstones: usize,
    pub(crate) dirty_bytes: usize,
    pub(crate) dirty_memberships: usize,
    pub(crate) settled_entries: usize,
    pub(crate) settled_bytes: usize,
    pub(crate) settled_memberships: usize,
    pub(crate) transient_page_entries: usize,
    pub(crate) transient_page_bytes: usize,
    pub(crate) oversized_bypasses: usize,
    pub(crate) lru_evictions: usize,
}

/// Deterministic operation counts for idle and single-change verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ColdHistoryOperationCounts {
    pub(crate) locked_visits: usize,
    pub(crate) sqlite_probes: usize,
    pub(crate) touched_projections: usize,
    pub(crate) stale_read_retries: usize,
    pub(crate) rehydrations: usize,
    pub(crate) full_save_cold_preserved: usize,
    pub(crate) full_save_streamed_units: usize,
}

/// Explicit error type ensuring SQLite/storage failures are never collapsed
/// into logical absence (`None`).
#[derive(Debug)]
pub(crate) enum ColdHistoryError {
    StorageFailure(anyhow::Error),
    IndexUnavailable(ColdHistoryIndexStatus),
    StaleReadExhausted { attempts: usize },
    InvalidOperation(String),
}

impl std::fmt::Display for ColdHistoryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StorageFailure(err) => write!(formatter, "cold-history storage failure: {err:#}"),
            Self::IndexUnavailable(status) => {
                write!(formatter, "cold-history index unavailable: {status:?}")
            }
            Self::StaleReadExhausted { attempts } => write!(
                formatter,
                "cold-history off-lock read remained stale after {attempts} attempt(s)"
            ),
            Self::InvalidOperation(message) => {
                write!(formatter, "invalid cold-history operation: {message}")
            }
        }
    }
}

impl std::error::Error for ColdHistoryError {}

impl From<anyhow::Error> for ColdHistoryError {
    fn from(err: anyhow::Error) -> Self {
        Self::StorageFailure(err)
    }
}

/// Snapshot of in-flight dirty entry versions captured for one persist
/// transaction so commit/rollback/superseding-mutation transitions are exact.
#[derive(Clone, Debug, Default)]
pub(crate) struct ColdHistoryPersistCapture {
    pub(crate) capture_id: u64,
    pub(crate) captured_durable_generation: u64,
    pub(crate) captured_versions: BTreeMap<(ColdHistoryField, String), u64>,
    pub(crate) field_header_totals: BTreeMap<ColdHistoryField, usize>,
    pub(crate) units: PersistMetadataUnits,
    pub(crate) patches: PersistMetadataCollectionPatches,
    pub(crate) omitted_fields: BTreeSet<ColdHistoryField>,
}

/// One field's hot state (active pinned rows, dirty/inflight overlay, live
/// reader pins, and resident-only derived index). Clean evicted cold rows
/// leave zero per-key resident directory entries behind.
#[derive(Debug)]
struct ColdHistoryFieldState {
    field: ColdHistoryField,
    logical_total: usize,
    durable_total: usize,
    durable_total_generation: u64,
    active_rows: BTreeMap<String, ColdHistoryRow>,
    dirty_rows: BTreeMap<String, ColdHistoryDirtyEntry>,
    pins: BTreeMap<String, BTreeSet<ColdHistoryPinKind>>,
    live_reader_pins: BTreeMap<String, usize>,
    resident_index: BTreeMap<ColdHistoryMembership, BTreeSet<String>>,
}

impl ColdHistoryFieldState {
    fn new(field: ColdHistoryField) -> Self {
        Self {
            field,
            logical_total: 0,
            durable_total: 0,
            durable_total_generation: 0,
            active_rows: BTreeMap::new(),
            dirty_rows: BTreeMap::new(),
            pins: BTreeMap::new(),
            live_reader_pins: BTreeMap::new(),
            resident_index: BTreeMap::new(),
        }
    }

    fn is_pinned(&self, item_key: &str) -> bool {
        self.pins
            .get(item_key)
            .is_some_and(|kinds| !kinds.is_empty())
            || self
                .live_reader_pins
                .get(item_key)
                .is_some_and(|count| *count > 0)
    }

    /// Unified eviction and settled-residency eligibility predicate shared
    /// across commit settlement, abort settlement, pin/live-reader release,
    /// direct eviction, and cold-read admission: ONLY clean rows (no dirty
    /// entry / unresolved write obligation) whose current decoded content is
    /// settled (`!row.inherently_active`) and that hold no explicit or
    /// live-reader pins may enter or be evicted from bounded settled memory.
    fn is_eligible_for_settled_eviction(&self, item_key: &str, row: &ColdHistoryRow) -> bool {
        !self.dirty_rows.contains_key(item_key)
            && !self.is_pinned(item_key)
            && !row.inherently_active
    }

    fn add_to_resident_index(
        &mut self,
        item_key: &str,
        memberships: &BTreeSet<ColdHistoryMembership>,
    ) {
        for membership in memberships {
            self.resident_index
                .entry(membership.clone())
                .or_default()
                .insert(item_key.to_owned());
        }
    }

    fn remove_from_resident_index(
        &mut self,
        item_key: &str,
        memberships: &BTreeSet<ColdHistoryMembership>,
    ) {
        for membership in memberships {
            if let Some(keys) = self.resident_index.get_mut(membership) {
                keys.remove(item_key);
                if keys.is_empty() {
                    self.resident_index.remove(membership);
                }
            }
        }
    }
}

/// Global settled LRU across all five cold-history fields combined, bounded by
/// finite entry, byte (rows + memberships), and membership budgets.
#[derive(Debug, Default)]
struct GlobalSettledLru {
    entries: BTreeMap<(ColdHistoryField, String), (ColdHistoryRow, u64)>,
    order: BTreeMap<u64, (ColdHistoryField, String)>,
    next_tick: u64,
    settled_bytes: usize,
    settled_memberships: usize,
    oversized_bypasses: usize,
    lru_evictions: usize,
}

impl GlobalSettledLru {
    fn touch(&mut self, field: ColdHistoryField, item_key: &str) -> Option<&ColdHistoryRow> {
        let key = (field, item_key.to_owned());
        let old_tick = self.entries.get(&key)?.1;
        self.order.remove(&old_tick);
        self.next_tick = self.next_tick.wrapping_add(1);
        let new_tick = self.next_tick;
        self.order.insert(new_tick, key.clone());
        let entry = self.entries.get_mut(&key)?;
        entry.1 = new_tick;
        Some(&entry.0)
    }

    fn remove(&mut self, field: ColdHistoryField, item_key: &str) -> Option<ColdHistoryRow> {
        let key = (field, item_key.to_owned());
        let (row, tick) = self.entries.remove(&key)?;
        self.order.remove(&tick);
        self.settled_bytes = self
            .settled_bytes
            .saturating_sub(row.total_resident_bytes());
        self.settled_memberships = self
            .settled_memberships
            .saturating_sub(row.memberships.len());
        Some(row)
    }

    fn insert_and_enforce(
        &mut self,
        budget: ColdHistoryBudget,
        fields: &mut BTreeMap<ColdHistoryField, ColdHistoryFieldState>,
        field: ColdHistoryField,
        row: ColdHistoryRow,
    ) -> bool {
        debug_assert!(
            !row.inherently_active,
            "inherently active rows must stay in active_rows and never enter settled LRU"
        );
        if let Some(previous) = self.remove(field, &row.item_key)
            && let Some(state) = fields.get_mut(&field)
        {
            state.remove_from_resident_index(&previous.item_key, &previous.memberships);
        }
        if budget.is_oversized(&row) {
            self.oversized_bypasses += 1;
            return false;
        }
        let item_key = row.item_key.clone();
        let row_bytes = row.total_resident_bytes();
        let row_memberships = row.memberships.len();

        // Evict LRU entries across all five fields until the new row fits within
        // entry, byte, and membership budgets together.
        while !self.order.is_empty()
            && (self.entries.len() + 1 > budget.max_settled_entries
                || self.settled_bytes + row_bytes > budget.max_settled_bytes
                || self.settled_memberships + row_memberships > budget.max_settled_memberships)
        {
            let Some((&oldest_tick, _)) = self.order.iter().next() else {
                break;
            };
            let Some((victim_field, victim_key)) = self.order.remove(&oldest_tick) else {
                break;
            };
            if let Some((victim_row, _)) = self.entries.remove(&(victim_field, victim_key.clone()))
            {
                self.settled_bytes = self
                    .settled_bytes
                    .saturating_sub(victim_row.total_resident_bytes());
                self.settled_memberships = self
                    .settled_memberships
                    .saturating_sub(victim_row.memberships.len());
                if let Some(victim_state) = fields.get_mut(&victim_field) {
                    victim_state.remove_from_resident_index(&victim_key, &victim_row.memberships);
                }
                self.lru_evictions += 1;
            }
        }

        if self.entries.len() + 1 > budget.max_settled_entries
            || self.settled_bytes + row_bytes > budget.max_settled_bytes
            || self.settled_memberships + row_memberships > budget.max_settled_memberships
        {
            self.oversized_bypasses += 1;
            return false;
        }

        self.next_tick = self.next_tick.wrapping_add(1);
        let tick = self.next_tick;
        if let Some(state) = fields.get_mut(&field) {
            state.add_to_resident_index(&item_key, &row.memberships);
        }
        self.settled_bytes += row_bytes;
        self.settled_memberships += row_memberships;
        self.order.insert(tick, (field, item_key.clone()));
        self.entries.insert((field, item_key), (row, tick));
        true
    }
}

/// Bounded resident cold-history state covering all five fields.
///
/// Generation contract: off-lock reads validate against SQLite's
/// `metadata_units_generation`. Every metadata commit on this store (including
/// commits that touch only non-cold fields) must advance `durable_generation`
/// via `complete_persist_commit` or `note_durable_metadata_generation` so cold
/// reads stay aligned without spurious stale-read retries.
#[derive(Debug)]
pub(crate) struct ColdHistoryResidentStore {
    budget: ColdHistoryBudget,
    durable_generation: u64,
    mutation_generation: u64,
    next_dirty_version: u64,
    next_capture_id: u64,
    fields: BTreeMap<ColdHistoryField, ColdHistoryFieldState>,
    settled: GlobalSettledLru,
    transient_page_entries: usize,
    transient_page_bytes: usize,
    ops: ColdHistoryOperationCounts,
}

impl ColdHistoryResidentStore {
    pub(crate) fn new(budget: ColdHistoryBudget, durable_generation: u64) -> Self {
        let mut fields = BTreeMap::new();
        for field in COLD_HISTORY_FIELDS {
            fields.insert(field, ColdHistoryFieldState::new(field));
        }
        Self {
            budget,
            durable_generation,
            mutation_generation: 0,
            next_dirty_version: 0,
            next_capture_id: 0,
            fields,
            settled: GlobalSettledLru::default(),
            transient_page_entries: 0,
            transient_page_bytes: 0,
            ops: ColdHistoryOperationCounts::default(),
        }
    }

    pub(crate) fn from_rebuild_report(
        budget: ColdHistoryBudget,
        report: &ColdHistoryRebuildReport,
    ) -> Self {
        let mut store = Self::new(budget, report.generation);
        for (&field, &total) in &report.logical_totals {
            if let Some(state) = store.fields.get_mut(&field) {
                state.logical_total = total;
                state.durable_total = total;
                state.durable_total_generation = report.generation;
            }
        }
        for (&field, rows) in &report.active_subset {
            if let Some(state) = store.fields.get_mut(&field) {
                for (item_key, unit) in rows {
                    let row = ColdHistoryRow::from_restored_unit(unit);
                    state.add_to_resident_index(item_key, &row.memberships);
                    let mut restored_pin_kinds = BTreeSet::new();
                    if unit.restored_pins.active_run_hint {
                        restored_pin_kinds.insert(ColdHistoryPinKind::ActiveRun);
                    }
                    if unit.restored_pins.unresolved_authority_hint {
                        restored_pin_kinds.insert(ColdHistoryPinKind::UnresolvedAuthority);
                    }
                    if unit.restored_pins.dependency {
                        restored_pin_kinds.insert(ColdHistoryPinKind::Dependency);
                    }
                    if !restored_pin_kinds.is_empty() {
                        // Restore each independent hint/dependency protection
                        // reason regardless of whether the row is also
                        // inherently active, while never fabricating a manual
                        // pin for inherent content activity alone.
                        state
                            .pins
                            .entry(item_key.clone())
                            .or_default()
                            .extend(restored_pin_kinds);
                    }
                    state.active_rows.insert(item_key.clone(), row);
                }
            }
        }
        store
    }

    pub(crate) fn budget(&self) -> ColdHistoryBudget {
        self.budget
    }

    pub(crate) fn durable_generation(&self) -> u64 {
        self.durable_generation
    }

    /// Advances `durable_generation` after a metadata commit that did not
    /// modify any cold-history field (preserving alignment with SQLite's
    /// `metadata_units_generation` for off-lock cold reads).
    pub(crate) fn note_durable_metadata_generation(&mut self, committed_generation: u64) {
        self.ops.locked_visits += 1;
        self.durable_generation = self.durable_generation.max(committed_generation);
    }

    pub(crate) fn mutation_generation(&self) -> u64 {
        self.mutation_generation
    }

    pub(crate) fn logical_total(&self, field: ColdHistoryField) -> usize {
        self.fields
            .get(&field)
            .map_or(0, |state| state.logical_total)
    }

    pub(crate) fn set_logical_total(&mut self, field: ColdHistoryField, total: usize) {
        if let Some(state) = self.fields.get_mut(&field) {
            state.logical_total = total;
        }
    }

    pub(crate) fn operation_counts(&self) -> ColdHistoryOperationCounts {
        self.ops
    }

    pub(crate) fn reset_operation_counts(&mut self) {
        self.ops = ColdHistoryOperationCounts::default();
    }

    pub(crate) fn residency_counts(&self) -> ColdHistoryResidencyCounts {
        let mut counts = ColdHistoryResidencyCounts {
            settled_entries: self.settled.entries.len(),
            settled_bytes: self.settled.settled_bytes,
            settled_memberships: self.settled.settled_memberships,
            transient_page_entries: self.transient_page_entries,
            transient_page_bytes: self.transient_page_bytes,
            oversized_bypasses: self.settled.oversized_bypasses,
            lru_evictions: self.settled.lru_evictions,
            ..ColdHistoryResidencyCounts::default()
        };
        for state in self.fields.values() {
            for row in state.active_rows.values() {
                counts.active_entries += 1;
                counts.active_bytes += row.total_resident_bytes();
                counts.active_memberships += row.memberships.len();
            }
            for (item_key, dirty) in &state.dirty_rows {
                counts.dirty_entries += 1;
                if matches!(dirty.state, ColdHistoryDirtyState::Tombstone) {
                    counts.dirty_tombstones += 1;
                }
                counts.dirty_bytes += dirty.resident_bytes(item_key);
                counts.dirty_memberships += dirty.membership_count();
            }
        }
        counts
    }

    /// Checks whether one physical key is currently resident in memory (dirty,
    /// active, or settled LRU).
    pub(crate) fn is_resident(&self, field: ColdHistoryField, item_key: &str) -> bool {
        let Some(state) = self.fields.get(&field) else {
            return false;
        };
        state.dirty_rows.contains_key(item_key)
            || state.active_rows.contains_key(item_key)
            || self
                .settled
                .entries
                .contains_key(&(field, item_key.to_owned()))
    }

    /// Returns a resident row if present (`Some(Some(row))`), an explicit
    /// uncommitted tombstone (`Some(None)`), or `None` on a cold miss.
    pub(crate) fn get_resident(
        &mut self,
        field: ColdHistoryField,
        item_key: &str,
    ) -> Option<Option<ColdHistoryRow>> {
        self.ops.locked_visits += 1;
        let state = self.fields.get(&field)?;
        if let Some(dirty) = state.dirty_rows.get(item_key) {
            return Some(match &dirty.state {
                ColdHistoryDirtyState::Upsert(row) => Some(row.clone()),
                ColdHistoryDirtyState::Tombstone => None,
            });
        }
        if let Some(row) = state.active_rows.get(item_key) {
            return Some(Some(row.clone()));
        }
        self.settled
            .touch(field, item_key)
            .map(|row| Some(row.clone()))
    }

    #[cfg(test)]
    pub(crate) fn owned_pin_count(&self, field: ColdHistoryField) -> usize {
        self.fields.get(&field).map_or(0, |state| state.pins.len())
    }

    #[cfg(test)]
    pub(crate) fn live_reader_pin_count(&self, field: ColdHistoryField) -> usize {
        self.fields
            .get(&field)
            .map_or(0, |state| state.live_reader_pins.len())
    }

    fn ensure_no_vec_live_reader_pins(
        &self,
        field: ColdHistoryField,
        start_ordinal: usize,
        total_len: usize,
        operation: &str,
    ) -> std::result::Result<(), ColdHistoryError> {
        if let Some(state) = self.fields.get(&field) {
            for ordinal in start_ordinal..total_len {
                let key = ColdHistoryField::physical_key_for_ordinal(ordinal);
                if state.live_reader_pins.contains_key(&key) {
                    return Err(ColdHistoryError::InvalidOperation(format!(
                        "cannot {operation} vector `{}` at ordinal {start_ordinal}: live reader pin active on `{key}`",
                        field.as_str()
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_stage_upsert(
        &self,
        field: ColdHistoryField,
        item_key: &str,
        value_json: &str,
        existed_durably: bool,
    ) -> std::result::Result<ColdHistoryRow, ColdHistoryError> {
        if field.is_vec() {
            let state = self.fields.get(&field).expect("known cold-history field");
            let Some(ordinal) = ColdHistoryField::ordinal_from_physical(item_key) else {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "invalid physical vector ordinal `{item_key}` for `{}`",
                    field.as_str()
                )));
            };
            if ordinal > state.logical_total {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "vector ordinal {ordinal} out of bounds for `{}` (logical_total={})",
                    field.as_str(),
                    state.logical_total
                )));
            }
            if !state.dirty_rows.contains_key(item_key) {
                if ordinal < state.logical_total && !existed_durably {
                    return Err(ColdHistoryError::InvalidOperation(format!(
                        "existing vector ordinal {ordinal} for `{}` (logical_total={}) must set existed_durably=true",
                        field.as_str(),
                        state.logical_total
                    )));
                }
                if ordinal == state.logical_total && existed_durably {
                    return Err(ColdHistoryError::InvalidOperation(format!(
                        "new vector append at ordinal {ordinal} for `{}` (logical_total={}) must set existed_durably=false",
                        field.as_str(),
                        state.logical_total
                    )));
                }
            }
        } else {
            if ColdHistoryField::logical_key_from_physical(item_key).is_none() {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "invalid physical map key `{item_key}` for `{}` (must start with '/')",
                    field.as_str()
                )));
            }
            let state = self.fields.get(&field).expect("known cold-history field");
            if !state.dirty_rows.contains_key(item_key)
                && !existed_durably
                && (state.active_rows.contains_key(item_key)
                    || self
                        .settled
                        .entries
                        .contains_key(&(field, item_key.to_owned())))
            {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "clean resident map key `{item_key}` for `{}` already exists durably and must set existed_durably=true",
                    field.as_str()
                )));
            }
        }
        ColdHistoryRow::from_unit_json(field, item_key.to_owned(), value_json.to_owned())
            .map_err(ColdHistoryError::StorageFailure)
    }

    fn apply_validated_upsert(
        &mut self,
        field: ColdHistoryField,
        row: ColdHistoryRow,
        existed_durably: bool,
        pins: impl IntoIterator<Item = ColdHistoryPinKind>,
    ) {
        let item_key = row.item_key.clone();
        self.ops.locked_visits += 1;
        self.ops.touched_projections += 1;
        self.mutation_generation = self.mutation_generation.wrapping_add(1);
        self.next_dirty_version = self.next_dirty_version.wrapping_add(1);
        let version = self.next_dirty_version;

        // Remove any prior clean settled copy first.
        if let Some(settled_row) = self.settled.remove(field, &item_key)
            && let Some(state) = self.fields.get_mut(&field)
        {
            state.remove_from_resident_index(&item_key, &settled_row.memberships);
        }

        let state = self
            .fields
            .get_mut(&field)
            .expect("known cold-history field");
        if let Some(active_row) = state.active_rows.remove(&item_key) {
            state.remove_from_resident_index(&item_key, &active_row.memberships);
        }

        let pin_set = state.pins.entry(item_key.clone()).or_default();
        for pin in pins {
            pin_set.insert(pin);
        }
        if pin_set.is_empty() {
            state.pins.remove(&item_key);
        }

        let previous_dirty = state.dirty_rows.remove(&item_key);
        let (effective_existed_durably, inflight_captures, highest_committed) = match previous_dirty
        {
            Some(prev) => {
                if let ColdHistoryDirtyState::Upsert(prev_row) = &prev.state {
                    state.remove_from_resident_index(&item_key, &prev_row.memberships);
                } else {
                    // Re-inserting over an uncommitted tombstone restores logical total.
                    state.logical_total += 1;
                }
                (
                    prev.existed_durably,
                    prev.inflight_captures,
                    prev.highest_committed,
                )
            }
            None => {
                if !existed_durably {
                    state.logical_total += 1;
                }
                (existed_durably, BTreeMap::new(), None)
            }
        };

        state.add_to_resident_index(&item_key, &row.memberships);
        state.dirty_rows.insert(
            item_key,
            ColdHistoryDirtyEntry {
                state: ColdHistoryDirtyState::Upsert(row),
                version,
                inflight_captures,
                highest_committed,
                existed_durably: effective_existed_durably,
            },
        );
    }

    /// Inserts or updates a row in dirty memory, pinning it until the matching
    /// durable commit succeeds. `existed_durably` must accurately reflect
    /// whether this physical key already exists in durable SQLite (true for
    /// updates/rehydrated cold keys, false for brand-new keys).
    ///
    /// For vector fields (`engramWorkNamingHistory`, `engramSourceSightings`),
    /// `item_key` must address either an existing logical ordinal
    /// (`ordinal < logical_total`) or an exact append at `logical_total`; gaps
    /// or out-of-bounds ordinals return `ColdHistoryError::InvalidOperation`
    /// without mutating resident state.
    pub(crate) fn stage_upsert(
        &mut self,
        field: ColdHistoryField,
        item_key: String,
        value_json: String,
        existed_durably: bool,
        pins: impl IntoIterator<Item = ColdHistoryPinKind>,
    ) -> std::result::Result<(), ColdHistoryError> {
        let row = self.validate_stage_upsert(field, &item_key, &value_json, existed_durably)?;
        self.apply_validated_upsert(field, row, existed_durably, pins);
        Ok(())
    }

    fn validate_stage_logical_delete(
        &self,
        field: ColdHistoryField,
        item_key: &str,
        existed_durably: bool,
    ) -> std::result::Result<(), ColdHistoryError> {
        if field.is_vec() {
            let state = self.fields.get(&field).expect("known cold-history field");
            let expected_tail = state.logical_total.checked_sub(1);
            let actual_ordinal = ColdHistoryField::ordinal_from_physical(item_key);
            if actual_ordinal.is_none() || actual_ordinal != expected_tail {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "non-tail vector deletion for `{}` `{item_key}` (logical_total={}) must use remove_vec_ordinal_atomic",
                    field.as_str(),
                    state.logical_total
                )));
            }
            let tail_ordinal = actual_ordinal.expect("tail ordinal checked above");
            self.ensure_no_vec_live_reader_pins(
                field,
                tail_ordinal,
                state.logical_total,
                "delete tail of",
            )?;
            if !state.dirty_rows.contains_key(item_key) && !existed_durably {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "non-dirty vector tail `{item_key}` for `{}` exists durably and must set existed_durably=true",
                    field.as_str()
                )));
            }
        } else {
            if ColdHistoryField::logical_key_from_physical(item_key).is_none() {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "invalid physical map key `{item_key}` for `{}` (must start with '/')",
                    field.as_str()
                )));
            }
            let state = self.fields.get(&field).expect("known cold-history field");
            if !state.dirty_rows.contains_key(item_key)
                && !existed_durably
                && (state.active_rows.contains_key(item_key)
                    || self
                        .settled
                        .entries
                        .contains_key(&(field, item_key.to_owned())))
            {
                return Err(ColdHistoryError::InvalidOperation(format!(
                    "clean resident map key `{item_key}` for `{}` already exists durably and must set existed_durably=true",
                    field.as_str()
                )));
            }
        }
        Ok(())
    }

    fn apply_validated_logical_delete(
        &mut self,
        field: ColdHistoryField,
        item_key: &str,
        existed_durably: bool,
    ) {
        self.ops.locked_visits += 1;
        self.ops.touched_projections += 1;
        self.mutation_generation = self.mutation_generation.wrapping_add(1);
        self.next_dirty_version = self.next_dirty_version.wrapping_add(1);
        let version = self.next_dirty_version;

        if let Some(settled_row) = self.settled.remove(field, item_key)
            && let Some(state) = self.fields.get_mut(&field)
        {
            state.remove_from_resident_index(item_key, &settled_row.memberships);
        }

        let state = self
            .fields
            .get_mut(&field)
            .expect("known cold-history field");
        if let Some(active_row) = state.active_rows.remove(item_key) {
            state.remove_from_resident_index(item_key, &active_row.memberships);
        }

        if let Some(prev) = state.dirty_rows.remove(item_key) {
            match prev.state {
                ColdHistoryDirtyState::Upsert(prev_row) => {
                    state.remove_from_resident_index(item_key, &prev_row.memberships);
                    state.logical_total = state.logical_total.saturating_sub(1);
                    // Detach owned row pins on accepted delete without
                    // disturbing independent live_reader_pins so a subsequent
                    // replacement before flush never inherits deleted-row pins.
                    state.pins.remove(item_key);
                    if prev.existed_durably || !prev.inflight_captures.is_empty() {
                        // Retain a tombstone covering durable existence AND
                        // every still-outstanding capture (including multiple
                        // overlapping insert captures or duplicate captures of
                        // the same version) until every owner resolves.
                        state.dirty_rows.insert(
                            item_key.to_owned(),
                            ColdHistoryDirtyEntry {
                                state: ColdHistoryDirtyState::Tombstone,
                                version,
                                inflight_captures: prev.inflight_captures,
                                highest_committed: prev.highest_committed,
                                existed_durably: prev.existed_durably,
                            },
                        );
                    }
                }
                ColdHistoryDirtyState::Tombstone => {
                    state.dirty_rows.insert(item_key.to_owned(), prev);
                }
            }
        } else if existed_durably {
            state.logical_total = state.logical_total.saturating_sub(1);
            // Detach owned row pins on accepted durable delete without
            // disturbing live_reader_pins so an immediate replacement before
            // flush never inherits the deleted row's pins.
            state.pins.remove(item_key);
            state.dirty_rows.insert(
                item_key.to_owned(),
                ColdHistoryDirtyEntry {
                    state: ColdHistoryDirtyState::Tombstone,
                    version,
                    inflight_captures: BTreeMap::new(),
                    highest_committed: None,
                    existed_durably: true,
                },
            );
        }
    }

    /// Stages an explicit logical delete (tombstone). Only explicit logical
    /// deletes remove durable records; clean eviction never stages a tombstone.
    ///
    /// For vector fields (`engramWorkNamingHistory`, `engramSourceSightings`),
    /// only the exact tail ordinal (`logical_total - 1`) may be logically
    /// deleted directly (and only when no live reader pin is held on that
    /// ordinal); deleting an interior ordinal must go through
    /// `ColdHistorySharedStore::remove_vec_ordinal_atomic` so ordinal shifts
    /// stay atomic and `truncate_tail` never deletes the wrong record.
    pub(crate) fn stage_logical_delete(
        &mut self,
        field: ColdHistoryField,
        item_key: &str,
        existed_durably: bool,
    ) -> std::result::Result<(), ColdHistoryError> {
        self.validate_stage_logical_delete(field, item_key, existed_durably)?;
        self.apply_validated_logical_delete(field, item_key, existed_durably);
        Ok(())
    }

    /// Adds a pin reason to a key. If the key is currently in settled LRU, it
    /// is promoted to `active_rows` so LRU eviction cannot drop it.
    pub(crate) fn pin_key(
        &mut self,
        field: ColdHistoryField,
        item_key: &str,
        kind: ColdHistoryPinKind,
    ) {
        self.ops.locked_visits += 1;
        if let Some(settled_row) = self.settled.remove(field, item_key)
            && let Some(state) = self.fields.get_mut(&field)
        {
            state.active_rows.insert(item_key.to_owned(), settled_row);
        }
        if let Some(state) = self.fields.get_mut(&field) {
            state
                .pins
                .entry(item_key.to_owned())
                .or_default()
                .insert(kind);
        }
    }

    /// Releases one pin reason. Only when ALL pin reasons AND live reader pins
    /// are gone (and the key is clean) does it transition from `active_rows`
    /// into the bounded `GlobalSettledLru` (or bypass if oversized).
    pub(crate) fn unpin_key(
        &mut self,
        field: ColdHistoryField,
        item_key: &str,
        kind: ColdHistoryPinKind,
    ) {
        self.ops.locked_visits += 1;
        let maybe_demote = {
            let Some(state) = self.fields.get_mut(&field) else {
                return;
            };
            if let Some(kinds) = state.pins.get_mut(item_key) {
                kinds.remove(&kind);
                if kinds.is_empty() {
                    state.pins.remove(item_key);
                }
            }
            let should_demote = state
                .active_rows
                .get(item_key)
                .is_some_and(|row| state.is_eligible_for_settled_eviction(item_key, row));
            if should_demote {
                state.active_rows.remove(item_key).inspect(|row| {
                    state.remove_from_resident_index(item_key, &row.memberships);
                })
            } else {
                None
            }
        };
        if let Some(row) = maybe_demote {
            self.settled
                .insert_and_enforce(self.budget, &mut self.fields, field, row);
        }
    }

    /// Acquires a live-reader pin on `(field, item_key)` until resolved.
    pub(crate) fn acquire_live_reader_pin(&mut self, field: ColdHistoryField, item_key: &str) {
        self.ops.locked_visits += 1;
        if let Some(settled_row) = self.settled.remove(field, item_key)
            && let Some(state) = self.fields.get_mut(&field)
        {
            state.active_rows.insert(item_key.to_owned(), settled_row);
        }
        if let Some(state) = self.fields.get_mut(&field) {
            *state
                .live_reader_pins
                .entry(item_key.to_owned())
                .or_default() += 1;
        }
    }

    /// Releases a live-reader pin. If no other pins, inherent activity, or
    /// dirty state remain, moves the row back into bounded settled retention
    /// (or drops if oversized).
    pub(crate) fn release_live_reader_pin(&mut self, field: ColdHistoryField, item_key: &str) {
        self.ops.locked_visits += 1;
        let maybe_demote = {
            let Some(state) = self.fields.get_mut(&field) else {
                return;
            };
            if let Some(count) = state.live_reader_pins.get_mut(item_key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.live_reader_pins.remove(item_key);
                }
            }
            let should_demote = state
                .active_rows
                .get(item_key)
                .is_some_and(|row| state.is_eligible_for_settled_eviction(item_key, row));
            if should_demote {
                state.active_rows.remove(item_key).inspect(|row| {
                    state.remove_from_resident_index(item_key, &row.memberships);
                })
            } else {
                None
            }
        };
        if let Some(row) = maybe_demote {
            self.settled
                .insert_and_enforce(self.budget, &mut self.fields, field, row);
        }
    }

    /// Explicitly evicts a clean, unpinned settled row (pure residency change:
    /// never creates a tombstone, never mutates `logical_total`, never deletes
    /// from SQLite). Returns `true` if evicted, `false` if inherently active,
    /// pinned, dirty, or absent.
    pub(crate) fn evict_clean_settled_key(
        &mut self,
        field: ColdHistoryField,
        item_key: &str,
    ) -> bool {
        self.ops.locked_visits += 1;
        let Some(state) = self.fields.get(&field) else {
            return false;
        };
        let Some((settled_row, _)) = self.settled.entries.get(&(field, item_key.to_owned())) else {
            return false;
        };
        if !state.is_eligible_for_settled_eviction(item_key, settled_row) {
            return false;
        }
        if let Some(row) = self.settled.remove(field, item_key) {
            if let Some(state) = self.fields.get_mut(&field) {
                state.remove_from_resident_index(item_key, &row.memberships);
            }
            self.settled.lru_evictions += 1;
            return true;
        }
        false
    }

    fn validate_compaction_delete_list<'a>(
        &self,
        field: ColdHistoryField,
        entries: &'a [(String, bool)],
    ) -> Result<Vec<(&'a str, bool)>> {
        let mut seen = BTreeMap::<&'a str, bool>::new();
        let mut plan = Vec::with_capacity(entries.len());
        for (key, existed) in entries {
            if let Some(&prev_existed) = seen.get(key.as_str()) {
                if prev_existed != *existed {
                    return Err(anyhow!(
                        "{}",
                        ColdHistoryError::InvalidOperation(format!(
                            "conflicting duplicate delete for `{}` `{key}` in compaction replacement",
                            field.as_str()
                        ))
                    ));
                }
                continue;
            }
            self.validate_stage_logical_delete(field, key, *existed)
                .map_err(|err| anyhow!("{err}"))?;
            seen.insert(key.as_str(), *existed);
            plan.push((key.as_str(), *existed));
        }
        Ok(plan)
    }

    /// Atomically stages a compaction replacement: validates the decoded
    /// compacted proof row and every registration/observation delete upfront
    /// (including duplicate/conflicting delete entries) using the shared
    /// validators before applying any mutation, so a rejected delete leaves
    /// resident rows, totals, indexes, versions, pins, and the next capture
    /// completely untouched.
    pub(crate) fn stage_compaction_replacement(
        &mut self,
        compacted_key: String,
        compacted_json: String,
        compacted_existed_durably: bool,
        replaced_registrations: &[(String, bool)],
        replaced_observations: &[(String, bool)],
    ) -> Result<()> {
        let compacted_row = self
            .validate_stage_upsert(
                ColdHistoryField::TestRunCompacted,
                &compacted_key,
                &compacted_json,
                compacted_existed_durably,
            )
            .map_err(|err| anyhow!("{err}"))?;

        let validated_regs = self.validate_compaction_delete_list(
            ColdHistoryField::TestRunRegistrations,
            replaced_registrations,
        )?;
        let validated_obs = self.validate_compaction_delete_list(
            ColdHistoryField::TestRunObservations,
            replaced_observations,
        )?;

        // All validations succeeded; apply the entire replacement plan without
        // any remaining fallible steps.
        self.apply_validated_upsert(
            ColdHistoryField::TestRunCompacted,
            compacted_row,
            compacted_existed_durably,
            [],
        );
        for (reg_key, existed) in validated_regs {
            self.apply_validated_logical_delete(
                ColdHistoryField::TestRunRegistrations,
                reg_key,
                existed,
            );
        }
        for (obs_key, existed) in validated_obs {
            self.apply_validated_logical_delete(
                ColdHistoryField::TestRunObservations,
                obs_key,
                existed,
            );
        }
        Ok(())
    }

    /// Captures all current dirty entries as an in-flight persist package
    /// preserving omitted cold units and exact logical totals for both delta
    /// and full saves. Dirty entries remain pinned until `complete_persist_commit`
    /// observes the matching version.
    pub(crate) fn begin_persist_capture(&mut self) -> ColdHistoryPersistCapture {
        self.ops.locked_visits += 1;
        self.next_capture_id = self.next_capture_id.wrapping_add(1);
        let capture_id = self.next_capture_id;
        let captured_durable_generation = self.durable_generation;
        let mut capture = ColdHistoryPersistCapture {
            capture_id,
            captured_durable_generation,
            ..ColdHistoryPersistCapture::default()
        };
        for (&field, state) in &mut self.fields {
            if state.dirty_rows.is_empty() {
                capture.omitted_fields.insert(field);
                self.ops.full_save_cold_preserved += state.logical_total;
                continue;
            }
            let field_name = field.as_str();
            capture
                .field_header_totals
                .insert(field, state.logical_total);
            capture.units.insert(
                (field_name.to_owned(), String::new()),
                (
                    field.header_kind().to_owned(),
                    state.logical_total.to_string(),
                ),
            );
            if field.is_map() {
                let mut removed_keys = Vec::new();
                let mut upserts = 0usize;
                for (item_key, dirty) in &mut state.dirty_rows {
                    match &dirty.state {
                        ColdHistoryDirtyState::Upsert(row) => {
                            dirty
                                .inflight_captures
                                .insert(capture_id, (dirty.version, true));
                            capture
                                .captured_versions
                                .insert((field, item_key.clone()), dirty.version);
                            upserts += 1;
                            capture.units.insert(
                                (field_name.to_owned(), item_key.clone()),
                                ("entry".to_owned(), row.value_json.clone()),
                            );
                        }
                        ColdHistoryDirtyState::Tombstone => {
                            if dirty.existed_durably {
                                dirty
                                    .inflight_captures
                                    .insert(capture_id, (dirty.version, false));
                                capture
                                    .captured_versions
                                    .insert((field, item_key.clone()), dirty.version);
                                if let Some(logical) =
                                    ColdHistoryField::logical_key_from_physical(item_key)
                                {
                                    removed_keys.push(logical.to_owned());
                                }
                            }
                        }
                    }
                }
                self.ops.full_save_cold_preserved += state.logical_total.saturating_sub(upserts);
                capture.patches.insert(
                    field_name,
                    PersistMetadataCollectionPatch::Map {
                        total_len: state.logical_total,
                        removed_keys,
                    },
                );
            } else {
                let mut indices = Vec::new();
                let mut durable_tombstone_ordinals = Vec::new();
                for (item_key, dirty) in &mut state.dirty_rows {
                    match &dirty.state {
                        ColdHistoryDirtyState::Upsert(row) => {
                            dirty
                                .inflight_captures
                                .insert(capture_id, (dirty.version, true));
                            capture
                                .captured_versions
                                .insert((field, item_key.clone()), dirty.version);
                            if let Some(ordinal) = ColdHistoryField::ordinal_from_physical(item_key)
                            {
                                indices.push(ordinal);
                                capture.units.insert(
                                    (field_name.to_owned(), item_key.clone()),
                                    ("entry".to_owned(), row.value_json.clone()),
                                );
                            }
                        }
                        ColdHistoryDirtyState::Tombstone => {
                            if dirty.existed_durably {
                                dirty
                                    .inflight_captures
                                    .insert(capture_id, (dirty.version, false));
                                capture
                                    .captured_versions
                                    .insert((field, item_key.clone()), dirty.version);
                                if let Some(ordinal) =
                                    ColdHistoryField::ordinal_from_physical(item_key)
                                {
                                    durable_tombstone_ordinals.push(ordinal);
                                }
                            }
                        }
                    }
                }
                indices.sort_unstable();
                durable_tombstone_ordinals.sort_unstable();
                let truncate_tail = if durable_tombstone_ordinals.is_empty() {
                    None
                } else {
                    let contiguous_tail = durable_tombstone_ordinals
                        .iter()
                        .enumerate()
                        .all(|(offset, &ord)| Some(ord) == state.logical_total.checked_add(offset));
                    let expected_old_len = if contiguous_tail
                        && state
                            .logical_total
                            .checked_add(durable_tombstone_ordinals.len())
                            == Some(state.durable_total)
                    {
                        state.durable_total
                    } else {
                        // Fail closed: if resident tombstones do not prove an
                        // exact contiguous tail of the durable descriptor,
                        // force `fail_stale` rather than truncating unchecked.
                        usize::MAX
                    };
                    Some(PersistMetadataVecTruncate {
                        expected_predecessor_generation: captured_durable_generation,
                        expected_old_len,
                    })
                };
                self.ops.full_save_cold_preserved +=
                    state.logical_total.saturating_sub(indices.len());
                capture.patches.insert(
                    field_name,
                    PersistMetadataCollectionPatch::Vec {
                        total_len: state.logical_total,
                        indices,
                        truncate_tail,
                    },
                );
            }
        }
        capture
    }

    fn capture_verified_key_coverage(
        capture: &ColdHistoryPersistCapture,
        field: ColdHistoryField,
        item_key: &str,
        is_upsert: bool,
    ) -> bool {
        if capture.omitted_fields.contains(&field) {
            return false;
        }
        if is_upsert {
            return capture
                .units
                .contains_key(&(field.as_str().to_owned(), item_key.to_owned()));
        }
        match capture.patches.get(field.as_str()) {
            Some(PersistMetadataCollectionPatch::Map { removed_keys, .. }) => {
                ColdHistoryField::logical_key_from_physical(item_key)
                    .is_some_and(|logical| removed_keys.iter().any(|k| k == logical))
            }
            Some(PersistMetadataCollectionPatch::Vec {
                total_len,
                truncate_tail: Some(trunc),
                ..
            }) => ColdHistoryField::ordinal_from_physical(item_key)
                .is_some_and(|ord| ord >= *total_len && ord < trunc.expected_old_len),
            _ => false,
        }
    }

    /// Commits a captured persist batch after durable SQLite COMMIT + integrity
    /// verification. Separates capture-owner release (`capture_id`, reconciled
    /// at most once regardless of callback order) from durable SQLite-state
    /// observation (strictly governed by the highest committed generation per
    /// key; an equal-generation commit advances the confirmed dirty version
    /// only when this capture ran on the exact same durable predecessor and
    /// explicitly covered the key in its verified write payload/patch). An
    /// entry settles only once every outstanding capture owner has resolved AND
    /// the highest committed SQLite generation matches the current dirty
    /// version (or durable absence for a superseding tombstone).
    pub(crate) fn complete_persist_commit(
        &mut self,
        committed_generation: u64,
        capture: &ColdHistoryPersistCapture,
    ) {
        self.ops.locked_visits += 1;
        self.durable_generation = self.durable_generation.max(committed_generation);
        let capture_id = capture.capture_id;
        for (&field, &written_total) in &capture.field_header_totals {
            if let Some(state) = self.fields.get_mut(&field)
                && (committed_generation > state.durable_total_generation
                    || (committed_generation == state.durable_total_generation
                        && state.durable_total == written_total))
            {
                state.durable_total = written_total;
                state.durable_total_generation = committed_generation;
            }
        }
        let mut to_settle: Vec<(ColdHistoryField, ColdHistoryRow)> = Vec::new();

        for &(field, ref item_key) in capture.captured_versions.keys() {
            let Some(state) = self.fields.get_mut(&field) else {
                continue;
            };
            enum DirtyResolution {
                Keep,
                Settle,
                RetireTombstone,
            }
            let resolution = if let Some(dirty) = state.dirty_rows.get_mut(item_key) {
                let Some((recorded_version, recorded_is_upsert)) =
                    dirty.inflight_captures.remove(&capture_id)
                else {
                    continue;
                };
                let apply_observation = match dirty.highest_committed {
                    None => true,
                    Some(prev) if committed_generation > prev.generation => true,
                    Some(prev) if committed_generation == prev.generation => {
                        // Accept an equal-generation commit ONLY when this
                        // capture was built on the exact same durable
                        // predecessor `prev.generation` and explicitly covered
                        // this key in its verified write payload/patch (proving
                        // SQLite verified exact byte/absence equality on a
                        // no-op commit), matches durable existence, and does
                        // not regress to an older dirty version.
                        capture.captured_durable_generation == committed_generation
                            && Self::capture_verified_key_coverage(
                                capture,
                                field,
                                item_key,
                                recorded_is_upsert,
                            )
                            && prev.existed_durably == recorded_is_upsert
                            && recorded_version >= prev.captured_version
                    }
                    Some(_) => false,
                };
                if apply_observation {
                    dirty.highest_committed = Some(ColdHistoryCommittedObservation {
                        generation: committed_generation,
                        existed_durably: recorded_is_upsert,
                        captured_version: recorded_version,
                    });
                    dirty.existed_durably = recorded_is_upsert;
                }
                let current_version_durable = dirty.highest_committed.is_some_and(|obs| {
                    obs.captured_version == dirty.version
                        && obs.existed_durably
                            == matches!(dirty.state, ColdHistoryDirtyState::Upsert(_))
                });
                if !dirty.inflight_captures.is_empty() {
                    DirtyResolution::Keep
                } else if current_version_durable {
                    DirtyResolution::Settle
                } else if matches!(dirty.state, ColdHistoryDirtyState::Tombstone)
                    && !dirty.existed_durably
                {
                    DirtyResolution::RetireTombstone
                } else {
                    DirtyResolution::Keep
                }
            } else {
                DirtyResolution::Keep
            };

            match resolution {
                DirtyResolution::Keep => {}
                DirtyResolution::RetireTombstone => {
                    state.dirty_rows.remove(item_key);
                    state.pins.remove(item_key);
                }
                DirtyResolution::Settle => {
                    let Some(dirty) = state.dirty_rows.remove(item_key) else {
                        continue;
                    };
                    match dirty.state {
                        ColdHistoryDirtyState::Upsert(row) => {
                            if state.is_eligible_for_settled_eviction(item_key, &row) {
                                state.remove_from_resident_index(item_key, &row.memberships);
                                to_settle.push((field, row));
                            } else {
                                state.active_rows.insert(item_key.clone(), row);
                            }
                        }
                        ColdHistoryDirtyState::Tombstone => {
                            state.pins.remove(item_key);
                        }
                    }
                }
            }
        }

        for (field, row) in to_settle {
            self.settled
                .insert_and_enforce(self.budget, &mut self.fields, field, row);
        }
    }

    /// Aborts a failed/rolled-back persist commit. Releases `capture_id` at
    /// most once without altering SQLite's highest observed commit generation;
    /// aborting one capture never releases another still-outstanding capture
    /// for the same key. Once the last outstanding capture resolves: if the
    /// highest committed SQLite generation matches the current dirty version,
    /// settle it; if an uncommitted tombstone has no durable row left, drop it
    /// and its owned row pins cleanly.
    pub(crate) fn abort_persist_commit(&mut self, capture: &ColdHistoryPersistCapture) {
        self.ops.locked_visits += 1;
        let capture_id = capture.capture_id;
        let mut to_settle: Vec<(ColdHistoryField, ColdHistoryRow)> = Vec::new();

        for &(field, ref item_key) in capture.captured_versions.keys() {
            let Some(state) = self.fields.get_mut(&field) else {
                continue;
            };
            enum AbortResolution {
                Keep,
                SettleCommitted,
                DropUncommittedTombstone,
            }
            let resolution = if let Some(dirty) = state.dirty_rows.get_mut(item_key) {
                if dirty.inflight_captures.remove(&capture_id).is_none() {
                    continue;
                }
                let current_version_durable = dirty.highest_committed.is_some_and(|obs| {
                    obs.captured_version == dirty.version
                        && obs.existed_durably
                            == matches!(dirty.state, ColdHistoryDirtyState::Upsert(_))
                });
                if !dirty.inflight_captures.is_empty() {
                    AbortResolution::Keep
                } else if current_version_durable {
                    AbortResolution::SettleCommitted
                } else if matches!(dirty.state, ColdHistoryDirtyState::Tombstone)
                    && !dirty.existed_durably
                {
                    AbortResolution::DropUncommittedTombstone
                } else {
                    AbortResolution::Keep
                }
            } else {
                AbortResolution::Keep
            };

            match resolution {
                AbortResolution::Keep => {}
                AbortResolution::DropUncommittedTombstone => {
                    state.dirty_rows.remove(item_key);
                    state.pins.remove(item_key);
                }
                AbortResolution::SettleCommitted => {
                    let Some(dirty) = state.dirty_rows.remove(item_key) else {
                        continue;
                    };
                    match dirty.state {
                        ColdHistoryDirtyState::Upsert(row) => {
                            if state.is_eligible_for_settled_eviction(item_key, &row) {
                                state.remove_from_resident_index(item_key, &row.memberships);
                                to_settle.push((field, row));
                            } else {
                                state.active_rows.insert(item_key.clone(), row);
                            }
                        }
                        ColdHistoryDirtyState::Tombstone => {
                            state.pins.remove(item_key);
                        }
                    }
                }
            }
        }

        for (field, row) in to_settle {
            self.settled
                .insert_and_enforce(self.budget, &mut self.fields, field, row);
        }
    }

    /// Captures the bounded hot overlay under the lock for one indexed query
    /// without scanning unrelated cold rows.
    fn capture_index_read_cut(
        &mut self,
        field: ColdHistoryField,
        membership: &ColdHistoryMembership,
    ) -> ColdHistoryReadCut {
        self.ops.locked_visits += 1;
        let state = self.fields.get(&field).expect("known cold-history field");
        let mut hot_matches = BTreeMap::new();
        let mut settled_hit_keys = Vec::new();
        if let Some(keys) = state.resident_index.get(membership) {
            for item_key in keys {
                if let Some(dirty) = state.dirty_rows.get(item_key) {
                    if let ColdHistoryDirtyState::Upsert(row) = &dirty.state {
                        hot_matches.insert(item_key.clone(), row.clone());
                    }
                } else if let Some(active) = state.active_rows.get(item_key) {
                    hot_matches.insert(item_key.clone(), active.clone());
                } else if let Some((settled, _)) =
                    self.settled.entries.get(&(field, item_key.clone()))
                {
                    hot_matches.insert(item_key.clone(), settled.clone());
                    settled_hit_keys.push(item_key.clone());
                }
            }
        }
        // Shadow EVERY key in `dirty_rows` so both uncommitted tombstones AND
        // rows whose memberships moved away from `membership` are shadowed when
        // merging with the SQLite snapshot.
        let dirty_shadowed_keys: BTreeSet<String> = state.dirty_rows.keys().cloned().collect();
        ColdHistoryReadCut {
            field,
            mutation_generation: self.mutation_generation,
            durable_generation: self.durable_generation,
            hot_matches,
            settled_hit_keys,
            dirty_shadowed_keys,
        }
    }

    /// Validates generation and durable basis, refreshes LRU recency for
    /// matched settled hits, installs fetched pinned misses into `active_rows`
    /// (preserving dirty precedence), and admits clean unpinned fetched rows
    /// into `GlobalSettledLru`.
    fn validate_and_publish_fetched(
        &mut self,
        cut_mutation_generation: u64,
        cut_durable_generation: u64,
        snapshot_generation: u64,
        field: ColdHistoryField,
        touched_settled_keys: &[String],
        fetched_rows: Vec<ColdHistoryRow>,
    ) -> bool {
        self.ops.locked_visits += 1;
        if self.mutation_generation != cut_mutation_generation
            || self.durable_generation != cut_durable_generation
            || snapshot_generation != cut_durable_generation
        {
            self.ops.stale_read_retries += 1;
            return false;
        }
        for item_key in touched_settled_keys {
            self.settled.touch(field, item_key);
        }
        for row in fetched_rows {
            let disposition = {
                let state = self
                    .fields
                    .get_mut(&field)
                    .expect("known cold-history field");
                if state.dirty_rows.contains_key(&row.item_key) {
                    // Dirty state always takes precedence over fetched durable rows.
                    None
                } else if !state.is_eligible_for_settled_eviction(&row.item_key, &row) {
                    // An inherently active row or a key pinned while cold retains
                    // the validated durable fetch directly in active residency
                    // until inherent activity clears and all pins release.
                    if let Some(prev_settled) = self.settled.remove(field, &row.item_key) {
                        state.remove_from_resident_index(&row.item_key, &prev_settled.memberships);
                    }
                    if !state.active_rows.contains_key(&row.item_key) {
                        state.add_to_resident_index(&row.item_key, &row.memberships);
                        state.active_rows.insert(row.item_key.clone(), row);
                    }
                    None
                } else if state.active_rows.contains_key(&row.item_key) {
                    None
                } else {
                    Some(row)
                }
            };
            if let Some(row) = disposition {
                self.settled
                    .insert_and_enforce(self.budget, &mut self.fields, field, row);
            }
        }
        true
    }
}

struct ColdHistoryReadCut {
    field: ColdHistoryField,
    mutation_generation: u64,
    durable_generation: u64,
    hot_matches: BTreeMap<String, ColdHistoryRow>,
    settled_hit_keys: Vec<String>,
    dirty_shadowed_keys: BTreeSet<String>,
}

/// Deterministic test hook boundary fired off-lock during shared cold-history
/// reads so concurrent races (replacement, delete, stale commit) can be
/// synchronized via channel rendezvous bounded by the shared deadlock guard
/// without sleeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColdHistoryOffLockHookPhase {
    BeforeSqliteSnapshot,
    AfterSqliteSnapshotBeforePublish,
}

#[cfg(test)]
type ColdHistoryOffLockHook = Arc<dyn Fn(ColdHistoryOffLockHookPhase, usize) + Send + Sync>;

/// Thread-safe coordinator pairing a `ColdHistoryResidentStore` (protected by
/// mutex, representing `StateInner`) with its durable SQLite database path for
/// off-lock snapshot reads, generation-validated publishing, rehydration before
/// mutation, atomic vector shifts, and streaming full materialization.
pub(crate) struct ColdHistorySharedStore {
    db_path: PathBuf,
    inner: Arc<Mutex<ColdHistoryResidentStore>>,
    page_size: usize,
    #[cfg(test)]
    off_lock_hook: Mutex<Option<ColdHistoryOffLockHook>>,
}

impl ColdHistorySharedStore {
    pub(crate) fn new(
        db_path: PathBuf,
        budget: ColdHistoryBudget,
        durable_generation: u64,
    ) -> Self {
        Self {
            db_path,
            inner: Arc::new(Mutex::new(ColdHistoryResidentStore::new(
                budget,
                durable_generation,
            ))),
            page_size: DEFAULT_COLD_HISTORY_PAGE_SIZE,
            #[cfg(test)]
            off_lock_hook: Mutex::new(None),
        }
    }

    pub(crate) fn with_page_size(mut self, page_size: usize) -> Self {
        self.page_size = page_size.max(1);
        self
    }

    pub(crate) fn db_path(&self) -> &Path {
        self.db_path.as_path()
    }

    pub(crate) fn lock_inner(&self) -> std::sync::MutexGuard<'_, ColdHistoryResidentStore> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn try_lock_inner(
        &self,
    ) -> std::result::Result<
        std::sync::MutexGuard<'_, ColdHistoryResidentStore>,
        std::sync::TryLockError<std::sync::MutexGuard<'_, ColdHistoryResidentStore>>,
    > {
        self.inner.try_lock()
    }

    #[cfg(test)]
    pub(crate) fn set_off_lock_hook(&self, hook: Option<ColdHistoryOffLockHook>) {
        *self
            .off_lock_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    fn fire_off_lock_hook(&self, _phase: ColdHistoryOffLockHookPhase, _attempt: usize) {
        #[cfg(test)]
        {
            let hook = self
                .off_lock_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook(_phase, _attempt);
            }
        }
    }

    /// Opens an existing SQLite store (including legacy stores missing or with
    /// incompatible `state_cold_history_index`), performs at most one
    /// consistent streaming rebuild if needed, and initializes the resident
    /// store with ONLY the active subset and exact logical totals.
    pub(crate) fn open_or_rebuild(
        db_path: PathBuf,
        budget: ColdHistoryBudget,
        pin_hints: &ColdHistoryRebuildPinHints,
        page_size: usize,
    ) -> Result<(Self, ColdHistoryRebuildReport)> {
        let page_size = page_size.max(1);
        // Check read-only first so already-current stores never take the write
        // lock or run a rebuild scan on reopen.
        let mut read_conn = open_sqlite_state_read_connection(db_path.as_path())?;
        let read_tx = read_conn.transaction()?;
        if let ColdHistoryIndexStatus::Current { generation } = cold_history_index_status(&read_tx)?
        {
            let mut logical_totals = BTreeMap::new();
            for field in COLD_HISTORY_FIELDS {
                logical_totals.insert(field, read_field_header_total(&read_tx, field)?);
            }
            // Restore the exact same active subset as a full rebuild
            // (inherently active rows via indexed `*Active` families, external
            // pin hints, and cross-field active-run dependencies) with zero
            // whole-history scan.
            let active_subset = restore_active_subset_from_current_index(&read_tx, pin_hints)?;
            drop(read_tx);
            let report = ColdHistoryRebuildReport {
                generation,
                rebuilt: false,
                logical_totals,
                active_subset,
                rows_streamed: 0,
                memberships_written: 0,
            };
            let resident = ColdHistoryResidentStore::from_rebuild_report(budget, &report);
            return Ok((
                Self {
                    db_path,
                    inner: Arc::new(Mutex::new(resident)),
                    page_size,
                    #[cfg(test)]
                    off_lock_hook: Mutex::new(None),
                },
                report,
            ));
        }
        drop(read_tx);
        drop(read_conn);

        // Missing, incompatible, or stale index: acquire writer lock and stream
        // one consistent rebuild transaction.
        let writer_lock = sqlite_state_write_lock(db_path.as_path());
        let _guard = lock_sqlite_state_writer(&writer_lock);
        let mut write_conn = open_sqlite_state_connection_unconfigured(db_path.as_path())?;
        let tx = write_conn.transaction()?;
        let report = ensure_cold_history_index_in_tx(&tx, pin_hints, page_size)?;
        tx.commit()?;
        let resident = ColdHistoryResidentStore::from_rebuild_report(budget, &report);
        Ok((
            Self {
                db_path,
                inner: Arc::new(Mutex::new(resident)),
                page_size,
                #[cfg(test)]
                off_lock_hook: Mutex::new(None),
            },
            report,
        ))
    }

    /// Point lookup by physical key `item_key` (`"/<key>"` or `"/{ord:020}"`).
    /// Serves hot/settled hits under lock with zero SQLite probes; on cold miss,
    /// reads off-lock from a consistent SQLite snapshot, validates generation
    /// before publishing, and retries stale reads off-lock. Failure is never
    /// treated as absence.
    pub(crate) fn get_by_physical_key(
        &self,
        field: ColdHistoryField,
        item_key: &str,
    ) -> std::result::Result<Option<ColdHistoryRow>, ColdHistoryError> {
        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            let (cut_mut_gen, cut_durable_gen) = {
                let mut guard = self.lock_inner();
                if let Some(hit) = guard.get_resident(field, item_key) {
                    return Ok(hit);
                }
                (guard.mutation_generation, guard.durable_generation)
            };

            self.fire_off_lock_hook(ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot, attempt);

            let (snapshot_generation, fetched) = {
                let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                    .map_err(ColdHistoryError::StorageFailure)?;
                let tx = conn
                    .transaction()
                    .context("failed to begin cold-history read snapshot")
                    .map_err(ColdHistoryError::StorageFailure)?;
                let snapshot_generation =
                    metadata_unit_generation(&tx).map_err(ColdHistoryError::StorageFailure)?;
                let raw = read_unit_by_pk(&tx, field, item_key)
                    .map_err(ColdHistoryError::StorageFailure)?;
                let row = match raw {
                    Some(value_json) => Some(
                        ColdHistoryRow::from_unit_json(field, item_key.to_owned(), value_json)
                            .map_err(ColdHistoryError::StorageFailure)?,
                    ),
                    None => None,
                };
                (snapshot_generation, row)
            };

            {
                let mut guard = self.lock_inner();
                guard.ops.sqlite_probes += 1;
            }

            self.fire_off_lock_hook(
                ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish,
                attempt,
            );

            let mut guard = self.lock_inner();
            let publish_rows = fetched.iter().cloned().collect::<Vec<_>>();
            if guard.validate_and_publish_fetched(
                cut_mut_gen,
                cut_durable_gen,
                snapshot_generation,
                field,
                &[],
                publish_rows,
            ) {
                return Ok(fetched);
            }
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: MAX_OFF_LOCK_STALE_RETRIES,
        })
    }

    /// Indexed query using the shared canonical `ColdHistoryQuery` definition.
    /// Captures hot matches + dirty shadowed keys under lock, reads consistent
    /// SQLite snapshot off-lock via `state_cold_history_index` + PK value fetch
    /// (avoiding unrelated rows and large unrelated payloads), merges by
    /// physical key while shadowing moved/tombstoned memberships, validates
    /// generation before publishing into bounded settled LRU, and retries stale
    /// reads off-lock.
    pub(crate) fn query(
        &self,
        query: &ColdHistoryQuery<'_>,
    ) -> std::result::Result<Vec<ColdHistoryRow>, ColdHistoryError> {
        let field = query.field();
        let membership = query
            .membership()
            .map_err(ColdHistoryError::StorageFailure)?;
        let exact_sighting_target = match query {
            ColdHistoryQuery::SightingExact(target) => Some(*target),
            _ => None,
        };

        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            let cut = {
                let mut guard = self.lock_inner();
                guard.capture_index_read_cut(field, &membership)
            };

            self.fire_off_lock_hook(ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot, attempt);

            let (snapshot_generation, cold_rows, transient_bytes) = {
                let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                    .map_err(ColdHistoryError::StorageFailure)?;
                let tx = conn
                    .transaction()
                    .context("failed to begin cold-history indexed snapshot")
                    .map_err(ColdHistoryError::StorageFailure)?;
                let status =
                    cold_history_index_status(&tx).map_err(ColdHistoryError::StorageFailure)?;
                let snapshot_generation = match status {
                    ColdHistoryIndexStatus::Current { generation } => generation,
                    other => return Err(ColdHistoryError::IndexUnavailable(other)),
                };
                let mut fetched = Vec::new();
                let mut page_bytes = 0usize;
                let mut cursor: Option<String> = None;
                loop {
                    let keys = page_index_keys(
                        &tx,
                        membership.family,
                        &membership.tuple_key,
                        field,
                        cursor.as_deref(),
                        self.page_size,
                    )
                    .map_err(ColdHistoryError::StorageFailure)?;
                    if keys.is_empty() {
                        break;
                    }
                    cursor = keys.last().cloned();
                    let unshadowed = keys
                        .into_iter()
                        .filter(|item_key| {
                            !cut.dirty_shadowed_keys.contains(item_key)
                                && !cut.hot_matches.contains_key(item_key)
                        })
                        .collect::<Vec<_>>();
                    if unshadowed.is_empty() {
                        continue;
                    }
                    let units = read_units_by_pks(&tx, field, &unshadowed)
                        .map_err(ColdHistoryError::StorageFailure)?;
                    for item_key in unshadowed {
                        if let Some(value_json) = units.get(&item_key) {
                            let row =
                                ColdHistoryRow::from_unit_json(field, item_key, value_json.clone())
                                    .map_err(ColdHistoryError::StorageFailure)?;
                            page_bytes += row.total_resident_bytes();
                            fetched.push(row);
                        }
                    }
                }
                (snapshot_generation, fetched, page_bytes)
            };

            {
                let mut guard = self.lock_inner();
                guard.ops.sqlite_probes += 1;
                guard.transient_page_entries += cold_rows.len();
                guard.transient_page_bytes += transient_bytes;
            }

            self.fire_off_lock_hook(
                ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish,
                attempt,
            );

            // Merge by physical key preserving exact key/ordinal order; hot
            // entries override SQLite and dirty_shadowed_keys shadow moved
            // memberships and tombstones.
            let mut merged: BTreeMap<String, ColdHistoryRow> = cut.hot_matches;
            for row in &cold_rows {
                if !cut.dirty_shadowed_keys.contains(&row.item_key) {
                    merged
                        .entry(row.item_key.clone())
                        .or_insert_with(|| row.clone());
                }
            }

            let valid = {
                let mut guard = self.lock_inner();
                guard.transient_page_entries =
                    guard.transient_page_entries.saturating_sub(cold_rows.len());
                guard.transient_page_bytes =
                    guard.transient_page_bytes.saturating_sub(transient_bytes);
                guard.validate_and_publish_fetched(
                    cut.mutation_generation,
                    cut.durable_generation,
                    snapshot_generation,
                    field,
                    &cut.settled_hit_keys,
                    cold_rows,
                )
            };

            if valid {
                let mut out: Vec<ColdHistoryRow> = merged.into_values().collect();
                if let Some(target) = exact_sighting_target {
                    let mut exact_matches = Vec::new();
                    for row in out {
                        let decoded: Value = serde_json::from_str(&row.value_json)
                            .context("failed to decode sighting JSON for exact comparison")
                            .map_err(ColdHistoryError::StorageFailure)?;
                        if &decoded == target {
                            exact_matches.push(row);
                        }
                    }
                    out = exact_matches;
                }
                return Ok(out);
            }
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: MAX_OFF_LOCK_STALE_RETRIES,
        })
    }

    /// Queries distinct indexed tuple keys for one family (e.g.,
    /// `ObsTerminalArtifactRun`, `ObsUnfinishedArtifactRun`), merging hot
    /// resident overlay and shadowing dirty moved/deleted entries.
    pub(crate) fn query_distinct_tuples(
        &self,
        family: ColdHistoryIndexFamily,
    ) -> std::result::Result<BTreeSet<String>, ColdHistoryError> {
        let field = family.field();
        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            let (cut_mut_gen, cut_durable_gen, hot_tuples, dirty_shadowed_keys) = {
                let mut guard = self.lock_inner();
                guard.ops.locked_visits += 1;
                let state = guard.fields.get(&field).expect("known field");
                let mut tuples = BTreeSet::new();
                for (membership, keys) in &state.resident_index {
                    if membership.family == family && !keys.is_empty() {
                        tuples.insert(membership.tuple_key.clone());
                    }
                }
                let shadowed = state.dirty_rows.keys().cloned().collect::<BTreeSet<_>>();
                (
                    guard.mutation_generation,
                    guard.durable_generation,
                    tuples,
                    shadowed,
                )
            };

            self.fire_off_lock_hook(ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot, attempt);

            let (snapshot_generation, disk_tuples) = {
                let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                    .map_err(ColdHistoryError::StorageFailure)?;
                let tx = conn
                    .transaction()
                    .context("failed to begin distinct-tuple snapshot")
                    .map_err(ColdHistoryError::StorageFailure)?;
                let status =
                    cold_history_index_status(&tx).map_err(ColdHistoryError::StorageFailure)?;
                let snapshot_generation = match status {
                    ColdHistoryIndexStatus::Current { generation } => generation,
                    other => return Err(ColdHistoryError::IndexUnavailable(other)),
                };
                let mut out = BTreeSet::new();
                if dirty_shadowed_keys.is_empty() {
                    let mut cursor: Option<String> = None;
                    loop {
                        let page = page_index_distinct_tuples(
                            &tx,
                            family,
                            field,
                            cursor.as_deref(),
                            self.page_size,
                        )
                        .map_err(ColdHistoryError::StorageFailure)?;
                        if page.is_empty() {
                            break;
                        }
                        cursor = page.last().cloned();
                        out.extend(page);
                    }
                } else {
                    let mut cursor: Option<(String, String)> = None;
                    loop {
                        let page = page_index_family_entries(
                            &tx,
                            family,
                            field,
                            cursor.as_ref().map(|(t, k)| (t.as_str(), k.as_str())),
                            self.page_size,
                        )
                        .map_err(ColdHistoryError::StorageFailure)?;
                        if page.is_empty() {
                            break;
                        }
                        cursor = page.last().cloned();
                        for (tuple_key, item_key) in page {
                            if !dirty_shadowed_keys.contains(&item_key) {
                                out.insert(tuple_key);
                            }
                        }
                    }
                }
                (snapshot_generation, out)
            };

            {
                let mut guard = self.lock_inner();
                guard.ops.sqlite_probes += 1;
            }

            self.fire_off_lock_hook(
                ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish,
                attempt,
            );

            let valid = {
                let mut guard = self.lock_inner();
                guard.validate_and_publish_fetched(
                    cut_mut_gen,
                    cut_durable_gen,
                    snapshot_generation,
                    field,
                    &[],
                    Vec::new(),
                )
            };
            if valid {
                let mut merged = hot_tuples;
                merged.extend(disk_tuples);
                return Ok(merged);
            }
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: MAX_OFF_LOCK_STALE_RETRIES,
        })
    }

    /// Rehydrates a cold key from SQLite before mutating it in memory, ensuring
    /// mutations never silently overwrite or lose cold durable content.
    pub(crate) fn rehydrate_before_mutation(
        &self,
        field: ColdHistoryField,
        item_key: &str,
        mutate: impl FnOnce(Option<&str>) -> Result<Option<String>>,
        pins: impl IntoIterator<Item = ColdHistoryPinKind>,
    ) -> std::result::Result<bool, ColdHistoryError> {
        let pin_vec: Vec<ColdHistoryPinKind> = pins.into_iter().collect();
        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            let existing = {
                let mut guard = self.lock_inner();
                if let Some(hit) = guard.get_resident(field, item_key) {
                    let existed_durably = match guard
                        .fields
                        .get(&field)
                        .and_then(|state| state.dirty_rows.get(item_key))
                    {
                        Some(dirty) => dirty.existed_durably,
                        None => hit.is_some(),
                    };
                    let current_json = hit.as_ref().map(|row| row.value_json.as_str());
                    let next = mutate(current_json).map_err(ColdHistoryError::StorageFailure)?;
                    return match next {
                        Some(next_json) => {
                            guard.stage_upsert(
                                field,
                                item_key.to_owned(),
                                next_json,
                                existed_durably,
                                pin_vec,
                            )?;
                            Ok(true)
                        }
                        None => {
                            if hit.is_some() {
                                guard.stage_logical_delete(field, item_key, existed_durably)?;
                                Ok(true)
                            } else {
                                Ok(false)
                            }
                        }
                    };
                }
                (guard.mutation_generation, guard.durable_generation)
            };

            // Cold miss: rehydrate off-lock from SQLite first.
            let (snapshot_generation, fetched_json) = {
                let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                    .map_err(ColdHistoryError::StorageFailure)?;
                let tx = conn
                    .transaction()
                    .context("failed to begin rehydration snapshot")
                    .map_err(ColdHistoryError::StorageFailure)?;
                let snapshot_generation =
                    metadata_unit_generation(&tx).map_err(ColdHistoryError::StorageFailure)?;
                let raw = read_unit_by_pk(&tx, field, item_key)
                    .map_err(ColdHistoryError::StorageFailure)?;
                (snapshot_generation, raw)
            };

            let mut guard = self.lock_inner();
            guard.ops.sqlite_probes += 1;
            guard.ops.rehydrations += 1;
            if guard.mutation_generation != existing.0
                || guard.durable_generation != existing.1
                || snapshot_generation != existing.1
            {
                guard.ops.stale_read_retries += 1;
                let _ = attempt;
                continue;
            }
            let existed_durably = fetched_json.is_some();
            let next = mutate(fetched_json.as_deref()).map_err(ColdHistoryError::StorageFailure)?;
            return match next {
                Some(next_json) => {
                    guard.stage_upsert(
                        field,
                        item_key.to_owned(),
                        next_json,
                        existed_durably,
                        pin_vec,
                    )?;
                    Ok(true)
                }
                None => {
                    if existed_durably {
                        guard.stage_logical_delete(field, item_key, true)?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                }
            };
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: MAX_OFF_LOCK_STALE_RETRIES,
        })
    }

    /// Removes one ordinal from a vector field (`engramWorkNamingHistory` or
    /// `engramSourceSightings`), rehydrating any cold tail ordinals so the
    /// ordinal shift is atomic while leaving any earlier cold prefix untouched.
    pub(crate) fn remove_vec_ordinal_atomic(
        &self,
        field: ColdHistoryField,
        remove_ordinal: usize,
    ) -> std::result::Result<(), ColdHistoryError> {
        if !field.is_vec() {
            return Err(ColdHistoryError::InvalidOperation(format!(
                "`{}` is not a vector field",
                field.as_str()
            )));
        }
        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            let (cut_mut_gen, cut_durable_gen, total_len, captured_resident, missing_tail_keys) = {
                let mut guard = self.lock_inner();
                let total_len = guard.logical_total(field);
                if remove_ordinal >= total_len {
                    return Err(ColdHistoryError::InvalidOperation(format!(
                        "ordinal {remove_ordinal} out of bounds (len {total_len})"
                    )));
                }
                guard.ensure_no_vec_live_reader_pins(field, remove_ordinal, total_len, "shift")?;
                // Capture resident suffix values at the cut so a lawful clean
                // eviction during the off-lock window never turns a valid
                // shift into a missing-ordinal error.
                let mut resident_suffix = BTreeMap::new();
                let mut missing = Vec::new();
                for ordinal in (remove_ordinal + 1)..total_len {
                    let key = ColdHistoryField::physical_key_for_ordinal(ordinal);
                    if let Some(Some(row)) = guard.get_resident(field, &key) {
                        resident_suffix.insert(ordinal, row.value_json);
                    } else {
                        missing.push(key);
                    }
                }
                (
                    guard.mutation_generation,
                    guard.durable_generation,
                    total_len,
                    resident_suffix,
                    missing,
                )
            };

            self.fire_off_lock_hook(ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot, attempt);

            let (snapshot_generation, rehydrated_tail) = if missing_tail_keys.is_empty() {
                (cut_durable_gen, BTreeMap::new())
            } else {
                let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                    .map_err(ColdHistoryError::StorageFailure)?;
                let tx = conn
                    .transaction()
                    .context("failed to begin vec-shift rehydration snapshot")
                    .map_err(ColdHistoryError::StorageFailure)?;
                let snapshot_generation =
                    metadata_unit_generation(&tx).map_err(ColdHistoryError::StorageFailure)?;
                let units = read_units_by_pks(&tx, field, &missing_tail_keys)
                    .map_err(ColdHistoryError::StorageFailure)?;
                (snapshot_generation, units)
            };

            self.fire_off_lock_hook(
                ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish,
                attempt,
            );

            let mut guard = self.lock_inner();
            if !missing_tail_keys.is_empty() {
                guard.ops.sqlite_probes += 1;
                guard.ops.rehydrations += rehydrated_tail.len();
            }
            if guard.mutation_generation != cut_mut_gen
                || guard.durable_generation != cut_durable_gen
                || snapshot_generation != cut_durable_gen
            {
                guard.ops.stale_read_retries += 1;
                continue;
            }

            guard.ensure_no_vec_live_reader_pins(field, remove_ordinal, total_len, "shift")?;

            // Collect shifted suffix values and pins before mutating ordinals
            // in place so pins follow their moved rows and removed-ordinal pins
            // never bleed onto shifted neighbors.
            let mut shifted_values = Vec::with_capacity(total_len - remove_ordinal - 1);
            for ordinal in (remove_ordinal + 1)..total_len {
                let old_key = ColdHistoryField::physical_key_for_ordinal(ordinal);
                let json = if let Some(Some(row)) = guard.get_resident(field, &old_key) {
                    row.value_json
                } else if let Some(json) = captured_resident.get(&ordinal) {
                    json.clone()
                } else if let Some(json) = rehydrated_tail.get(&old_key) {
                    json.clone()
                } else {
                    return Err(ColdHistoryError::StorageFailure(anyhow!(
                        "missing durable vector ordinal `{old_key}` during atomic shift"
                    )));
                };
                // Validate unit decoding before clearing or mutating any pins.
                let _ = extract_unit_from_json(field, &json)
                    .map_err(ColdHistoryError::StorageFailure)?;
                let (moved_pins, existed_at_dest) = {
                    let dest_key = ColdHistoryField::physical_key_for_ordinal(ordinal - 1);
                    let state = guard.fields.get(&field).expect("known field");
                    let pins = state.pins.get(&old_key).cloned().unwrap_or_default();
                    let existed = match state.dirty_rows.get(&dest_key) {
                        Some(dirty) => dirty.existed_durably,
                        None => true,
                    };
                    (pins, existed)
                };
                shifted_values.push((ordinal - 1, json, existed_at_dest, moved_pins));
            }

            if let Some(state) = guard.fields.get_mut(&field) {
                for ordinal in remove_ordinal..total_len {
                    let key = ColdHistoryField::physical_key_for_ordinal(ordinal);
                    state.pins.remove(&key);
                }
            }

            for (dest_ordinal, json, existed_at_dest, moved_pins) in shifted_values {
                let dest_key = ColdHistoryField::physical_key_for_ordinal(dest_ordinal);
                guard.stage_upsert(field, dest_key, json, existed_at_dest, moved_pins)?;
            }
            let tail_key = ColdHistoryField::physical_key_for_ordinal(total_len - 1);
            let tail_existed_durably = {
                let state = guard.fields.get(&field).expect("known field");
                match state.dirty_rows.get(&tail_key) {
                    Some(dirty) => dirty.existed_durably,
                    None => true,
                }
            };
            guard.stage_logical_delete(field, &tail_key, tail_existed_durably)?;
            return Ok(());
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: MAX_OFF_LOCK_STALE_RETRIES,
        })
    }

    /// Streams the logically complete, ordered view of one field (merging
    /// durable SQLite pages with the hot dirty overlay and skipping tombstones)
    /// without materializing all cold units in memory at once. Retries stale
    /// snapshots before yielding any row and validates generation after stream
    /// completion.
    pub(crate) fn stream_complete_field(
        &self,
        field: ColdHistoryField,
        mut visitor: impl FnMut(&str, &str) -> Result<ControlFlow<()>>,
    ) -> std::result::Result<(), ColdHistoryError> {
        let mut last_attempt = 0usize;
        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            last_attempt = attempt + 1;
            let (cut_mut_gen, cut_durable_gen, dirty_upserts, dirty_tombstones) = {
                let mut guard = self.lock_inner();
                guard.ops.locked_visits += 1;
                let state = guard.fields.get(&field).expect("known field");
                let mut upserts = BTreeMap::new();
                let mut tombstones = BTreeSet::new();
                for (item_key, dirty) in &state.dirty_rows {
                    match &dirty.state {
                        ColdHistoryDirtyState::Upsert(row) => {
                            upserts.insert(item_key.clone(), row.value_json.clone());
                        }
                        ColdHistoryDirtyState::Tombstone => {
                            tombstones.insert(item_key.clone());
                        }
                    }
                }
                (
                    guard.mutation_generation,
                    guard.durable_generation,
                    upserts,
                    tombstones,
                )
            };

            self.fire_off_lock_hook(ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot, attempt);

            let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                .map_err(ColdHistoryError::StorageFailure)?;
            let tx = conn
                .transaction()
                .context("failed to begin streaming materialization snapshot")
                .map_err(ColdHistoryError::StorageFailure)?;
            let snapshot_generation =
                metadata_unit_generation(&tx).map_err(ColdHistoryError::StorageFailure)?;
            if snapshot_generation != cut_durable_gen {
                let mut guard = self.lock_inner();
                guard.ops.sqlite_probes += 1;
                guard.ops.stale_read_retries += 1;
                continue;
            }

            self.fire_off_lock_hook(
                ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish,
                attempt,
            );

            let mut hot_iter = dirty_upserts.iter().peekable();
            let mut streamed_count = 0usize;
            let mut emitted_any = false;
            let mut stale_before_first_emit = false;

            // Validate the fixed SQLite read-snapshot generation together with
            // resident mutation & durable generations under the lock right
            // before the very first visitor invocation (from either hot
            // overlay or SQLite), releasing the lock BEFORE calling `visitor`.
            let mut emit_row = |key: &str, json: &str| -> Result<ControlFlow<()>> {
                if !emitted_any {
                    let still_consistent = {
                        let mut guard = self.lock_inner();
                        guard.ops.locked_visits += 1;
                        let consistent = snapshot_generation == cut_durable_gen
                            && guard.mutation_generation == cut_mut_gen
                            && guard.durable_generation == cut_durable_gen;
                        if !consistent {
                            guard.ops.sqlite_probes += 1;
                            guard.ops.stale_read_retries += 1;
                        }
                        consistent
                    };
                    if !still_consistent {
                        stale_before_first_emit = true;
                        return Ok(ControlFlow::Break(()));
                    }
                    emitted_any = true;
                }
                streamed_count += 1;
                visitor(key, json)
            };

            let mut broke_during_disk = false;
            stream_field_units(&tx, field, self.page_size, |disk_key, disk_json| {
                while let Some(&(hot_key, hot_json)) = hot_iter.peek() {
                    if hot_key.as_str() < disk_key {
                        if let ControlFlow::Break(()) = emit_row(hot_key, hot_json)? {
                            broke_during_disk = true;
                            return Ok(ControlFlow::Break(()));
                        }
                        hot_iter.next();
                    } else {
                        break;
                    }
                }
                if dirty_tombstones.contains(disk_key) {
                    return Ok(ControlFlow::Continue(()));
                }
                if let Some(&(hot_key, hot_json)) = hot_iter.peek()
                    && hot_key.as_str() == disk_key
                {
                    hot_iter.next();
                    let flow = emit_row(hot_key, hot_json)?;
                    if matches!(flow, ControlFlow::Break(())) {
                        broke_during_disk = true;
                    }
                    return Ok(flow);
                }
                let flow = emit_row(disk_key, disk_json)?;
                if matches!(flow, ControlFlow::Break(())) {
                    broke_during_disk = true;
                }
                Ok(flow)
            })
            .map_err(ColdHistoryError::StorageFailure)?;

            if !broke_during_disk {
                for (hot_key, hot_json) in hot_iter {
                    if let ControlFlow::Break(()) =
                        emit_row(hot_key, hot_json).map_err(ColdHistoryError::StorageFailure)?
                    {
                        break;
                    }
                }
            }
            drop(emit_row);

            if stale_before_first_emit {
                continue;
            }

            let mut guard = self.lock_inner();
            guard.ops.sqlite_probes += 1;
            guard.ops.full_save_streamed_units += streamed_count;
            if snapshot_generation != cut_durable_gen
                || guard.mutation_generation != cut_mut_gen
                || guard.durable_generation != cut_durable_gen
            {
                if !emitted_any {
                    guard.ops.stale_read_retries += 1;
                    continue;
                }
                return Err(ColdHistoryError::StaleReadExhausted {
                    attempts: last_attempt,
                });
            }
            return Ok(());
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: last_attempt,
        })
    }

    /// Ordered keyset page across the logically complete field (hot + cold,
    /// skipping tombstones), validating generation and retrying stale reads
    /// off-lock.
    pub(crate) fn page_complete_field_keys(
        &self,
        field: ColdHistoryField,
        after_item_key: Option<&str>,
        limit: usize,
    ) -> std::result::Result<Vec<String>, ColdHistoryError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        for attempt in 0..MAX_OFF_LOCK_STALE_RETRIES {
            let (cut_mut_gen, cut_durable_gen, dirty_upserts, dirty_tombstones) = {
                let mut guard = self.lock_inner();
                guard.ops.locked_visits += 1;
                let state = guard.fields.get(&field).expect("known field");
                let mut upserts = BTreeSet::new();
                let mut tombstones = BTreeSet::new();
                for (item_key, dirty) in &state.dirty_rows {
                    if after_item_key.is_some_and(|after| item_key.as_str() <= after) {
                        continue;
                    }
                    match dirty.state {
                        ColdHistoryDirtyState::Upsert(_) => {
                            upserts.insert(item_key.clone());
                        }
                        ColdHistoryDirtyState::Tombstone => {
                            tombstones.insert(item_key.clone());
                        }
                    }
                }
                (
                    guard.mutation_generation,
                    guard.durable_generation,
                    upserts,
                    tombstones,
                )
            };

            self.fire_off_lock_hook(ColdHistoryOffLockHookPhase::BeforeSqliteSnapshot, attempt);

            let (snapshot_generation, merged) = {
                let mut conn = open_sqlite_state_read_connection(self.db_path.as_path())
                    .map_err(ColdHistoryError::StorageFailure)?;
                let tx = conn
                    .transaction()
                    .context("failed to begin field-key page snapshot")
                    .map_err(ColdHistoryError::StorageFailure)?;
                let snapshot_generation =
                    metadata_unit_generation(&tx).map_err(ColdHistoryError::StorageFailure)?;

                let mut merged = BTreeSet::new();
                for key in dirty_upserts.iter().take(limit) {
                    merged.insert(key.clone());
                }
                let mut cursor = after_item_key.map(str::to_owned);
                let mut kept_disk = 0usize;
                while kept_disk < limit {
                    let page = page_field_keys(&tx, field, cursor.as_deref(), limit)
                        .map_err(ColdHistoryError::StorageFailure)?;
                    if page.is_empty() {
                        break;
                    }
                    cursor = page.last().cloned();
                    for key in page {
                        if !dirty_tombstones.contains(&key) {
                            merged.insert(key);
                            kept_disk += 1;
                            if kept_disk >= limit {
                                break;
                            }
                        }
                    }
                }
                (snapshot_generation, merged)
            };

            {
                let mut guard = self.lock_inner();
                guard.ops.sqlite_probes += 1;
            }

            self.fire_off_lock_hook(
                ColdHistoryOffLockHookPhase::AfterSqliteSnapshotBeforePublish,
                attempt,
            );

            let valid = {
                let mut guard = self.lock_inner();
                guard.validate_and_publish_fetched(
                    cut_mut_gen,
                    cut_durable_gen,
                    snapshot_generation,
                    field,
                    &[],
                    Vec::new(),
                )
            };
            if valid {
                return Ok(merged.into_iter().take(limit).collect());
            }
        }
        Err(ColdHistoryError::StaleReadExhausted {
            attempts: MAX_OFF_LOCK_STALE_RETRIES,
        })
    }
}
