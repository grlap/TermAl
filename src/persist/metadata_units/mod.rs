// Metadata is stored as independent root fields and collection entries. A
// session transaction writes its counters and changed entries, never app_state.
// The old metadata image is retained only as migration/rollback provenance.

use crate::engram::session_obligations::EngramSessionObligationLedger;
use crate::persist::PersistMetadataUnitObservation;
use crate::persist::PersistedState;
use crate::persist::cold_history::extract::ColdHistoryField;
use crate::persist::cold_history::sqlite_index::{
    ColdHistoryIndexStatus, ColdHistoryIndexUpsertOutcome, cold_history_index_status,
    delete_cold_history_index_entry_in_tx, invalidate_cold_history_index_in_tx,
    upsert_cold_history_index_entry_in_tx, write_cold_history_index_generation,
};
#[cfg(test)]
use crate::persist::prepare_sqlite_obligation_reader_floor;
use crate::persist::sqlite_obligations::{
    checkpoint_ledger_units, checkpoint_write_cut_index_with_summary_previous,
    parse_checkpoint_ledger_units,
};
use crate::persist::{
    ENGRAM_IMPORT_RECONCILIATION_FIELD, engram_import_reconciliation_writer_floor_retained,
    validate_metadata_unit_inventory_for_store,
};
use crate::persist::{
    PersistCheckpointMirrorIndex, SerializedPersistedSession, ensure_sqlite_table_rowid_storage,
};
use crate::test_run::DirtyKeyEpoch;
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

pub(crate) type PersistMetadataUnitKey = (String, String);
pub(crate) type PersistMetadataUnitValue = (String, String);
pub(crate) type PersistMetadataUnits = BTreeMap<PersistMetadataUnitKey, PersistMetadataUnitValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersistMetadataUnitKind {
    Value,
    Object,
    Array,
    Entry,
    Other,
}

impl PersistMetadataUnitKind {
    pub(crate) fn from_str(kind: &str) -> Self {
        match kind {
            "value" => Self::Value,
            "object" => Self::Object,
            "array" => Self::Array,
            "entry" => Self::Entry,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PersistMetadataUnitSummary {
    pub(crate) kind: PersistMetadataUnitKind,
    pub(crate) encoded_bytes: usize,
    pub(crate) tag: u64,
}

const _: () = assert!(std::mem::size_of::<PersistMetadataUnitSummary>() <= 24);

pub(crate) type PersistMetadataUnitSummaries =
    BTreeMap<PersistMetadataUnitKey, PersistMetadataUnitSummary>;

pub(crate) type PersistMetadataVerifiedPrevious =
    HashMap<PersistMetadataUnitKey, Option<PersistMetadataUnitValue>>;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_METADATA_UNIT_TAG_OVERRIDE: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_metadata_unit_tag_override<T>(tag: u64, f: impl FnOnce() -> T) -> T {
    struct ResetGuard(Option<u64>);
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            TEST_METADATA_UNIT_TAG_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let previous = TEST_METADATA_UNIT_TAG_OVERRIDE.with(|cell| cell.replace(Some(tag)));
    let _guard = ResetGuard(previous);
    f()
}

pub(super) const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
pub(super) const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

pub(crate) fn compute_metadata_unit_tag(kind: &str, encoded: &str) -> u64 {
    #[cfg(test)]
    if let Some(forced) = TEST_METADATA_UNIT_TAG_OVERRIDE.with(|cell| cell.get()) {
        return forced;
    }
    let mut hash = FNV1A_OFFSET_BASIS;
    for &byte in kind.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(FNV1A_PRIME);
    for &byte in encoded.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

impl PersistMetadataUnitSummary {
    pub(crate) fn from_unit(
        _key: &PersistMetadataUnitKey,
        (kind, encoded): &PersistMetadataUnitValue,
    ) -> Self {
        Self {
            kind: PersistMetadataUnitKind::from_str(kind),
            encoded_bytes: encoded.len(),
            tag: compute_metadata_unit_tag(kind, encoded),
        }
    }

    #[cfg(test)]
    pub(crate) fn retained_payload_bytes(&self) -> usize {
        // Exhaustively destructure every field so adding any raw or
        // reconstructable payload field to `PersistMetadataUnitSummary` fails
        // to compile until accounted for.
        let Self {
            kind,
            encoded_bytes,
            tag,
        } = *self;
        let _ = (kind, encoded_bytes, tag);
        0
    }
}

pub(crate) fn summarize_metadata_units(
    units: &PersistMetadataUnits,
) -> PersistMetadataUnitSummaries {
    units
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                PersistMetadataUnitSummary::from_unit(key, value),
            )
        })
        .collect()
}

pub(crate) fn read_verified_previous_unit<'a>(
    connection: &rusqlite::Connection,
    verified_previous: &'a mut PersistMetadataVerifiedPrevious,
    key: &PersistMetadataUnitKey,
) -> Result<Option<&'a PersistMetadataUnitValue>> {
    if !verified_previous.contains_key(key) {
        let stored = read_metadata_unit_at(connection, &key.0, &key.1)?;
        verified_previous.insert(key.clone(), stored);
    }
    Ok(verified_previous
        .get(key)
        .and_then(|stored| stored.as_ref()))
}

/// Checks whether a desired unit matches a cached compact summary.
/// A matching tag never proves equality on its own: exact equality is always
/// verified against the transient loaded map or the exact SQLite row in the
/// same consistent transaction (memoized per key within the write).
pub(crate) fn metadata_unit_matches_previous(
    connection: Option<&rusqlite::Connection>,
    loaded_previous: Option<&PersistMetadataUnits>,
    verified_previous: &mut PersistMetadataVerifiedPrevious,
    key: &PersistMetadataUnitKey,
    prev: &PersistMetadataUnitSummary,
    desired: &PersistMetadataUnitValue,
) -> Result<bool> {
    let desired_summary = PersistMetadataUnitSummary::from_unit(key, desired);
    if prev.kind == PersistMetadataUnitKind::Other
        || prev.kind != desired_summary.kind
        || prev.encoded_bytes != desired_summary.encoded_bytes
        || prev.tag != desired_summary.tag
    {
        return Ok(false);
    }
    if let Some(loaded) = loaded_previous {
        return Ok(loaded.get(key) == Some(desired));
    }
    if let Some(connection) = connection {
        return Ok(
            read_verified_previous_unit(connection, verified_previous, key)? == Some(desired),
        );
    }
    Ok(false)
}

mod tracking;
pub(crate) use tracking::{
    DirtyIndexEpoch, PersistMapUpdateOutcome, PersistMetadataStamp, PersistMetadataWatermarks,
    PersistTracked, PersistTrackedVec,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PersistCollectionDirtyCursor {
    Map(DirtyKeyEpoch),
    Vec { epoch: DirtyIndexEpoch, len: usize },
}

/// Predecessor-bound truncation authorization for a `Vec` metadata patch.
/// Prevents an older capture from truncating newer durable ordinals or a
/// same-length replacement committed at a later metadata generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PersistMetadataVecTruncate {
    pub(crate) expected_predecessor_generation: u64,
    pub(crate) expected_old_len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PersistMetadataCollectionPatch {
    Map {
        total_len: usize,
        removed_keys: Vec<String>,
    },
    Vec {
        total_len: usize,
        indices: Vec<usize>,
        truncate_tail: Option<PersistMetadataVecTruncate>,
    },
}

pub(crate) type PersistMetadataCollectionPatches =
    BTreeMap<&'static str, PersistMetadataCollectionPatch>;

#[derive(Clone, Default)]
pub(crate) struct PersistMetadataWatermarkState {
    pub(crate) stamps: PersistMetadataWatermarks,
    pub(crate) collection_cursors: BTreeMap<&'static str, PersistCollectionDirtyCursor>,
    pub(crate) obligation_units: Option<Arc<PersistMetadataUnits>>,
}

#[derive(Clone)]
pub(crate) struct PersistMetadataCollectionCapture {
    pub(crate) watermarks: Arc<Mutex<PersistMetadataWatermarkState>>,
    pub(crate) selected: PersistMetadataWatermarks,
    pub(crate) selected_cursors: BTreeMap<&'static str, PersistCollectionDirtyCursor>,
    pub(crate) omitted: BTreeSet<&'static str>,
    pub(crate) patches: PersistMetadataCollectionPatches,
    pub(crate) image_stamps: PersistMetadataWatermarks,
    pub(crate) adopted_obligation_units: Option<Arc<PersistMetadataUnits>>,
}

/// Another writer committed metadata after this image was captured, so the
/// image is refused and nothing of it is written.
#[derive(Debug)]
pub(crate) struct PersistMetadataSnapshotStale;

impl std::fmt::Display for PersistMetadataSnapshotStale {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("stale metadata snapshot: durable predecessor changed")
    }
}

impl std::error::Error for PersistMetadataSnapshotStale {}

// The source's known durable predecessor is distinct from the writer cache.
// Capturing never samples a newer database beside an older desired image.
#[derive(Clone, Default)]
pub(crate) struct PersistMetadataCapture {
    pub(crate) known: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) predecessor: u64,
    pub(crate) applied: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) committed_obligation_units: Arc<Mutex<Option<Arc<PersistMetadataUnits>>>>,
    pub(crate) collections: Option<PersistMetadataCollectionCapture>,
}

impl PersistMetadataCapture {
    pub(crate) fn omits(&self, field: &str) -> bool {
        self.collections
            .as_ref()
            .is_some_and(|capture| capture.omitted.contains(field))
    }

    pub(crate) fn adopted_obligation_units(&self) -> Option<&PersistMetadataUnits> {
        self.collections
            .as_ref()
            .and_then(|capture| capture.adopted_obligation_units.as_deref())
    }

    pub(crate) fn new(known: Arc<std::sync::atomic::AtomicU64>) -> Self {
        let predecessor = known.load(std::sync::atomic::Ordering::Acquire);
        Self {
            known,
            predecessor,
            applied: Arc::default(),
            committed_obligation_units: Arc::default(),
            collections: None,
        }
    }

    pub(crate) fn verify(&self, generation: u64) -> Result<()> {
        if generation != self.predecessor {
            return Err(PersistMetadataSnapshotStale.into());
        }
        Ok(())
    }

    pub(crate) fn require_recapture(&self, field: &'static str) {
        if let Some(capture) = &self.collections {
            let mut watermarks = capture
                .watermarks
                .lock()
                .expect("metadata watermarks poisoned");
            watermarks.stamps.remove(field);
            watermarks.collection_cursors.remove(field);
            if field == "engramSessionObligations" {
                watermarks.obligation_units = None;
            }
        }
    }

    pub(crate) fn selects(&self, field: &str) -> bool {
        self.collections
            .as_ref()
            .is_some_and(|capture| capture.selected.contains_key(field))
    }

    pub(crate) fn committed(
        &self,
        generation: u64,
        committed_obligation_units: Option<PersistMetadataUnits>,
    ) {
        if self.selects("engramSessionObligations")
            && let Some(obligations) = committed_obligation_units
        {
            *self
                .committed_obligation_units
                .lock()
                .expect("committed obligation units poisoned") = Some(Arc::new(obligations));
        }
        self.applied
            .store(generation, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn adopt(&self, generation: u64, metadata: &PersistedState) {
        let mut watermarks = self.collections.as_ref().map(|capture| {
            capture
                .watermarks
                .lock()
                .expect("metadata watermarks poisoned")
        });
        let adopted = self
            .known
            .compare_exchange(
                self.predecessor,
                generation,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok();
        if adopted {
            if let (Some(capture), Some(watermarks)) = (&self.collections, &mut watermarks) {
                for (field, image_stamp) in &capture.image_stamps {
                    if metadata.metadata_collection_stamp(field).as_ref() != Some(image_stamp) {
                        // An edited snapshot no longer represents the captured
                        // source. Select that source field again next time.
                        watermarks.stamps.remove(field);
                        watermarks.collection_cursors.remove(field);
                        if *field == "engramSessionObligations" {
                            watermarks.obligation_units = None;
                        }
                    } else if let Some(stamp) = capture.selected.get(field) {
                        watermarks.stamps.insert(field, stamp.clone());
                        if let Some(cursor) = capture.selected_cursors.get(field) {
                            watermarks.collection_cursors.insert(field, *cursor);
                        } else {
                            watermarks.collection_cursors.remove(field);
                        }
                        if *field == "engramSessionObligations" {
                            watermarks.obligation_units = self
                                .committed_obligation_units
                                .lock()
                                .expect("committed obligation units poisoned")
                                .clone();
                        }
                    }
                }
            }
        }
    }

    // Only a caller still holding the authoritative StateInner may adopt a
    // synchronous snapshot. A post-commit integrity error still fails its
    // receipt; a fresh source capture can reapply it after normal checks.
    pub(super) fn adopt_own_committed(&self, metadata: &PersistedState) {
        let applied = self.applied.load(std::sync::atomic::Ordering::Acquire);
        if applied != 0 {
            self.adopt(applied, metadata);
        }
    }
}

// Large JSON blobs belong in a rowid table: WITHOUT ROWID stores full rows in
// the primary-key B-tree, where even key comparisons in interior nodes can
// allocate and read entire overflow records via uncached OS reads.
pub(crate) const SQLITE_METADATA_UNITS_SCHEMA: &str = "
    CREATE TABLE state_metadata_units (
      field_name TEXT NOT NULL,
      item_key TEXT NOT NULL,
      kind TEXT NOT NULL,
      value_json TEXT NOT NULL,
      PRIMARY KEY(field_name, item_key)
    );
";

pub(crate) fn ensure_sqlite_metadata_units_rowid_storage(
    connection: &rusqlite::Connection,
) -> Result<()> {
    ensure_sqlite_table_rowid_storage(
        connection,
        "state_metadata_units",
        "field_name, item_key, kind, value_json",
        "metadata-units",
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PersistMetadataFieldTotals {
    pub(crate) units: usize,
    pub(crate) encoded_bytes: usize,
}

pub(crate) fn compute_metadata_unit_field_totals(
    units: &PersistMetadataUnits,
) -> BTreeMap<String, PersistMetadataFieldTotals> {
    let mut totals = BTreeMap::<String, PersistMetadataFieldTotals>::new();
    for ((field, _), (_, encoded)) in units {
        let entry = totals.entry(field.clone()).or_default();
        entry.units += 1;
        entry.encoded_bytes = entry.encoded_bytes.saturating_add(encoded.len());
    }
    totals
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestMetadataUnitWriteStats {
    pub(crate) omitted_entries_cloned: usize,
    pub(crate) entries_compared: usize,
    pub(crate) observation_entries_scanned: usize,
    pub(crate) federation_cache_hits: usize,
    pub(crate) federation_full_checks: usize,
    pub(crate) entries_cloned: usize,
    pub(crate) full_collection_clones: usize,
    pub(crate) entries_serialized: usize,
    pub(crate) patch_captures: usize,
    pub(crate) patch_writes: usize,
    pub(crate) patch_fallbacks: usize,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_METADATA_UNIT_WRITE_STATS: std::cell::Cell<TestMetadataUnitWriteStats> =
        const { std::cell::Cell::new(TestMetadataUnitWriteStats {
            omitted_entries_cloned: 0,
            entries_compared: 0,
            observation_entries_scanned: 0,
            federation_cache_hits: 0,
            federation_full_checks: 0,
            entries_cloned: 0,
            full_collection_clones: 0,
            entries_serialized: 0,
            patch_captures: 0,
            patch_writes: 0,
            patch_fallbacks: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn record_test_metadata_write_stat(
    update: impl FnOnce(&mut TestMetadataUnitWriteStats),
) {
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| {
        let mut stats = cell.get();
        update(&mut stats);
        cell.set(stats);
    });
}

pub(crate) struct PersistMetadataUnitCache {
    pub(crate) generation: u64,
    pub(crate) units: PersistMetadataUnitSummaries,
    pub(crate) field_totals: BTreeMap<String, PersistMetadataFieldTotals>,
    // Derived from the exact encoded ledger unit, never an authority source.
    // `None` means either no ledger is present or digest-index construction was
    // deferred on an unchanged cut until a fallback check needs it.
    pub(crate) checkpoint_index: Option<Arc<PersistCheckpointMirrorIndex>>,
    // Transient parsed ledger carried from a cold unchanged metadata write to
    // the same transaction's write-cut check so a fallback check avoids a
    // second decode; cleared before retaining this cache across commits.
    pub(crate) deferred_checkpoint_ledger: Option<EngramSessionObligationLedger>,
    pub(crate) changed_checkpoint_owners: BTreeSet<String>,
    pub(crate) fence_index: Option<PersistFenceMetadataIndex>,
    pub(crate) fence_metadata_version: Option<PersistFenceMetadataVersion>,
    pub(crate) cold_history_index_synced: bool,
}

pub(crate) struct PersistMetadataWriteResult {
    pub(crate) cache: PersistMetadataUnitCache,
    // Transient snapshot of `engramSessionObligations` units captured only when
    // the current capture selected that field; passed to
    // `PersistMetadataCapture::committed` after COMMIT and never retained on
    // `PersistMetadataUnitCache`.
    pub(crate) committed_obligation_units: Option<PersistMetadataUnits>,
}

pub(crate) enum PersistMetadataWriteCache {
    Current(PersistMetadataUnitCache),
    Revalidate(PersistMetadataUnitCache),
}

mod codec;
pub(crate) use codec::*;
mod fence_index;
use fence_index::PersistFenceMetadataIndex;
pub(crate) use fence_index::PersistFenceMetadataKey;

/// Captured on this writer connection while it still owns the committed cut.
#[derive(PartialEq, Eq)]
pub(crate) struct PersistFenceMetadataVersion {
    pub(crate) data_version: i64,
    pub(crate) schema_version: i64,
    pub(crate) total_changes: u64,
}

impl PersistMetadataUnitCache {
    /// Deterministic count of JSON payload bytes retained across this cache's
    /// unit summaries, fence index, and transient checkpoint-ledger carrier.
    /// After commit this must remain zero.
    #[cfg(test)]
    pub(crate) fn retained_json_bytes(&self) -> usize {
        let units_payload: usize = self
            .units
            .values()
            .map(PersistMetadataUnitSummary::retained_payload_bytes)
            .sum();
        let fence_payload = self
            .fence_index
            .as_ref()
            .map_or(0, PersistFenceMetadataIndex::retained_payload_bytes);
        let deferred_ledger_payload = self
            .deferred_checkpoint_ledger
            .as_ref()
            .and_then(|ledger| serde_json::to_vec(ledger).ok())
            .map_or(0, |encoded| encoded.len());
        units_payload + fence_payload + deferred_ledger_payload
    }
}

pub(crate) fn read_keyed_fence_metadata(
    connection: &rusqlite::Connection,
    cache: Option<&PersistMetadataUnitCache>,
    fields: &[&str],
    key: PersistFenceMetadataKey<'_>,
) -> Result<Option<PersistedState>> {
    if let Some(cache) = cache
        && let Some(index) = &cache.fence_index
    {
        debug_assert!(!connection.is_autocommit());
        // The first query establishes the deferred read snapshot. Later
        // queries and any accompanying session proof use that same cut.
        let generation = metadata_unit_generation(connection)?;
        let version = PersistFenceMetadataVersion {
            data_version: connection.pragma_query_value(None, "data_version", |row| row.get(0))?,
            schema_version: connection
                .pragma_query_value(None, "schema_version", |row| row.get(0))?,
            total_changes: connection.total_changes(),
        };
        if generation == cache.generation
            && cache.fence_metadata_version.as_ref() == Some(&version)
            && matches!(
                persisted_metadata_storage_version(connection)?.as_str(),
                crate::persist::SQLITE_SCHEMA_VERSION
                    | crate::persist::SQLITE_IMPORT_RECONCILIATION_SCHEMA_VERSION
            )
        {
            return codec::read_indexed_fence_metadata(connection, fields, &key, index);
        }
    }
    read_metadata_for_fence(connection, fields)
}

pub(crate) fn metadata_counter(units: &PersistMetadataUnits, name: &str) -> Result<u64> {
    let Some((kind, encoded)) = units.get(&(name.to_owned(), String::new())) else {
        return Ok(0);
    };
    if kind != "value" {
        return Err(anyhow!("invalid allocation counter unit"));
    }
    serde_json::from_str(encoded).context("invalid allocation counter")
}

pub(crate) fn reserve_metadata_identity(
    units: &mut PersistMetadataUnits,
    name: &str,
    id: &str,
    prefix: &str,
) -> Result<()> {
    let Some(number) = id.strip_prefix(prefix) else {
        return Ok(());
    };
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(());
    }
    let next = number
        .parse::<u64>()
        .context("invalid numeric identity")?
        .checked_add(1)
        .ok_or_else(|| anyhow!("numeric identity space exhausted"))?;
    if next > metadata_counter(units, name)? {
        units.insert(
            (name.to_owned(), String::new()),
            ("value".into(), next.to_string()),
        );
    }
    Ok(())
}

fn metadata_counter_from_previous(
    connection: &rusqlite::Connection,
    loaded_previous: Option<&PersistMetadataUnits>,
    verified_previous: &mut PersistMetadataVerifiedPrevious,
    previous_units: &PersistMetadataUnitSummaries,
    name: &str,
) -> Result<u64> {
    let key = (name.to_owned(), String::new());
    let Some(prev) = previous_units.get(&key) else {
        return Ok(0);
    };
    if prev.kind != PersistMetadataUnitKind::Value {
        return Err(anyhow!("invalid allocation counter unit"));
    }
    if let Some(loaded) = loaded_previous {
        return metadata_counter(loaded, name);
    }
    let Some((kind, encoded)) = read_verified_previous_unit(connection, verified_previous, &key)?
    else {
        return Ok(0);
    };
    if kind != "value" {
        return Err(anyhow!("invalid allocation counter unit"));
    }
    serde_json::from_str(encoded).context("invalid allocation counter")
}

pub(crate) fn write_metadata_units(
    connection: &rusqlite::Connection,
    desired: PersistMetadataUnits,
    cached: Option<PersistMetadataWriteCache>,
    sessions: &[SerializedPersistedSession],
    capture: Option<&PersistMetadataCapture>,
    coupled_changes: bool,
) -> Result<PersistMetadataUnitCache> {
    if capture
        .and_then(|capture| capture.collections.as_ref())
        .is_some_and(|collections| !collections.patches.is_empty())
    {
        return Err(anyhow!(
            "patched metadata capture requires active patch projection"
        ));
    }
    write_metadata_units_with_patches(
        connection,
        desired,
        None,
        cached,
        sessions,
        capture,
        coupled_changes,
        false,
    )
    .map(|result| result.cache)
}

pub(crate) fn write_metadata_units_with_patches(
    connection: &rusqlite::Connection,
    mut desired: PersistMetadataUnits,
    active_patches: Option<&PersistMetadataCollectionPatches>,
    cached: Option<PersistMetadataWriteCache>,
    sessions: &[SerializedPersistedSession],
    capture: Option<&PersistMetadataCapture>,
    coupled_changes: bool,
    build_fence_index: bool,
) -> Result<PersistMetadataWriteResult> {
    let generation = metadata_unit_generation(connection)?;
    if let Some(capture) = capture {
        capture.verify(generation)?;
    }
    let (
        mut previous_units,
        loaded_previous,
        previous_field_totals,
        previous_checkpoint_index,
        mut fence_index,
        has_validated_checkpoint_ledger,
        mut cold_history_index_synced,
    ) = match cached {
        Some(PersistMetadataWriteCache::Current(cache)) if cache.generation == generation => (
            cache.units,
            None,
            cache.field_totals,
            cache.checkpoint_index,
            cache.fence_index,
            true,
            cache.cold_history_index_synced,
        ),
        cached => {
            let loaded = read_metadata_units_unchecked(connection)?;
            if capture.is_some()
                && loaded.is_empty()
                && !metadata_units_are_uninitialized(connection)?
            {
                return Err(anyhow!(
                    "missing metadata authority in an initialized store"
                ));
            }
            if capture.is_some() && (!loaded.is_empty() || generation != 0) {
                validate_metadata_unit_inventory_for_store(connection, &loaded)?;
                metadata_units_to_value(&loaded)?;
            }
            // A foreign write invalidates fence addresses. Reuse a cached
            // checkpoint index on Revalidate only when the metadata generation
            // is unchanged and the exact adopted obligation ledger matches the
            // freshly loaded SQLite rows byte-for-byte (never via tag equality).
            let checkpoint_index = match cached {
                Some(PersistMetadataWriteCache::Revalidate(cache))
                    if cache.generation == generation
                        && capture
                            .and_then(|capture| capture.adopted_obligation_units())
                            .is_some_and(|adopted| {
                                adopted.iter().eq(checkpoint_ledger_units(&loaded))
                            }) =>
                {
                    cache.checkpoint_index
                }
                _ => None,
            };
            let has_validated_checkpoint_ledger = checkpoint_index.is_some();
            // Build the compact fence index directly from the transient loaded
            // units already in memory so cold and Revalidate writes never scan
            // the five indexed fields a second time.
            let fence_index = if build_fence_index {
                let has_triggers = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger')",
                    [],
                    |row| row.get::<_, bool>(0),
                )?;
                if !has_triggers {
                    PersistFenceMetadataIndex::from_units(&loaded).ok()
                } else {
                    None
                }
            } else {
                None
            };
            let totals = compute_metadata_unit_field_totals(&loaded);
            let summaries = summarize_metadata_units(&loaded);
            let cold_history_index_synced = matches!(
                cold_history_index_status(connection)?,
                ColdHistoryIndexStatus::Current {
                    generation: indexed_generation
                } if indexed_generation == generation
            );
            (
                summaries,
                Some(loaded),
                totals,
                checkpoint_index,
                fence_index,
                has_validated_checkpoint_ledger,
                cold_history_index_synced,
            )
        }
    };
    let mut verified_previous = PersistMetadataVerifiedPrevious::new();
    let retain_import_reconciliation =
        engram_import_reconciliation_writer_floor_retained(connection, &desired)?;
    let mut retained_fields = BTreeSet::<String>::new();
    if retain_import_reconciliation {
        retained_fields.insert(ENGRAM_IMPORT_RECONCILIATION_FIELD.to_owned());
    }
    if let Some(collections) = capture.and_then(|capture| capture.collections.as_ref()) {
        for &field in &collections.omitted {
            if !desired.contains_key(&(field.to_owned(), String::new())) {
                retained_fields.insert(field.to_owned());
            }
        }
    }
    // Retained omitted fields with zero keys in `desired` stay untouched in
    // place inside `previous_units` without cloning, scanning, or diffing.
    // If a caller supplied stray keys under a retained field without its root
    // descriptor, preserve the exact prior merge behavior for that field only
    // by reading the stored field rows from the consistent transaction.
    let mut untouched_retained = BTreeSet::<String>::new();
    for field in retained_fields {
        let has_desired_keys = desired
            .range((field.clone(), String::new())..)
            .next()
            .is_some_and(|((name, _), _)| name == &field);
        if !has_desired_keys {
            untouched_retained.insert(field);
        } else {
            let stored_field = match &loaded_previous {
                Some(loaded) => loaded
                    .range((field.clone(), String::new())..)
                    .take_while(|((name, _), _)| name == &field)
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<PersistMetadataUnits>(),
                None => read_metadata_units_for_field(connection, &field)?,
            };
            for ((prev_field, key), value) in stored_field {
                #[cfg(test)]
                record_test_metadata_write_stat(|stats| stats.omitted_entries_cloned += 1);
                desired.insert((prev_field, key), value);
            }
        }
    }
    // Preserve consumed identities even when a full snapshot was captured
    // before a newer record was materialized, or a session has been deleted.
    for name in ["revision", "nextSessionNumber", "nextMessageNumber"] {
        let next = metadata_counter(&desired, name)?.max(metadata_counter_from_previous(
            connection,
            loaded_previous.as_ref(),
            &mut verified_previous,
            &previous_units,
            name,
        )?);
        desired.insert(
            (name.to_owned(), String::new()),
            ("value".into(), next.to_string()),
        );
    }
    for session in sessions {
        if !session.local_identity_namespace {
            continue;
        }
        reserve_metadata_identity(
            &mut desired,
            "nextSessionNumber",
            &session.session_id,
            "session-",
        )?;
        for message in &session.messages {
            reserve_metadata_identity(
                &mut desired,
                "nextMessageNumber",
                &message.message_id,
                "message-",
            )?;
        }
    }
    let (checkpoint_index, deferred_checkpoint_ledger, changed_checkpoint_owners) =
        if untouched_retained.contains("engramSessionObligations") {
            if has_validated_checkpoint_ledger {
                (previous_checkpoint_index, None, BTreeSet::new())
            } else {
                let stored_obligations = loaded_previous.as_ref().ok_or_else(|| {
                    anyhow!("unvalidated write path requires loaded SQLite units")
                })?;
                if capture
                    .and_then(|capture| capture.adopted_obligation_units())
                    .is_some_and(|adopted| {
                        adopted
                            .iter()
                            .eq(checkpoint_ledger_units(stored_obligations))
                    })
                {
                    let deferred = parse_checkpoint_ledger_units(stored_obligations)?;
                    (None, deferred, BTreeSet::new())
                } else {
                    // Without a validated binding to the stored obligation ledger
                    // (missing adoption or external/same-connection divergence at
                    // the same metadata generation), refuse the omitted capture so
                    // the writer recaptures the authoritative in-memory ledger.
                    if let Some(capture) = capture {
                        capture.require_recapture("engramSessionObligations");
                    }
                    return Err(PersistMetadataSnapshotStale.into());
                }
            }
        } else {
            checkpoint_write_cut_index_with_summary_previous(
                Some(connection),
                &previous_units,
                loaded_previous.as_ref(),
                &mut verified_previous,
                &desired,
                previous_checkpoint_index.as_ref(),
                has_validated_checkpoint_ledger,
            )?
        };

    let empty_patches = PersistMetadataCollectionPatches::new();
    let active_patches = active_patches.unwrap_or(&empty_patches);
    let mut patched_field_names = BTreeSet::<String>::new();
    for (&field, patch) in active_patches {
        let Some(capture_ref) = capture else {
            return Err(anyhow!(
                "patched metadata write for `{field}` requires a verified capture"
            ));
        };
        let fail_stale = || -> anyhow::Error {
            capture_ref.require_recapture(field);
            PersistMetadataSnapshotStale.into()
        };
        if untouched_retained.contains(field) {
            return Err(fail_stale());
        }
        let field_owned = field.to_owned();
        let desc_key = (field_owned.clone(), String::new());
        let Some(prev_desc) = previous_units.get(&desc_key) else {
            return Err(fail_stale());
        };
        let old_len = {
            let raw = match &loaded_previous {
                Some(loaded) => loaded.get(&desc_key),
                None => read_verified_previous_unit(connection, &mut verified_previous, &desc_key)?,
            };
            match raw.and_then(|(_, encoded)| serde_json::from_str::<usize>(encoded).ok()) {
                Some(len) => len,
                None => return Err(fail_stale()),
            }
        };
        match patch {
            PersistMetadataCollectionPatch::Map {
                total_len,
                removed_keys,
            } => {
                if prev_desc.kind != PersistMetadataUnitKind::Object
                    || desired.get(&(field_owned.clone(), String::new()))
                        != Some(&("object".to_owned(), total_len.to_string()))
                {
                    return Err(fail_stale());
                }
                let mut expected_len = old_len;
                let mut seen_removed = BTreeSet::new();
                for key in removed_keys {
                    if !seen_removed.insert(key.as_str()) {
                        return Err(fail_stale());
                    }
                    let unit_key = (field_owned.clone(), format!("/{key}"));
                    if desired.contains_key(&unit_key) {
                        return Err(fail_stale());
                    }
                    if previous_units.contains_key(&unit_key) {
                        expected_len = match expected_len.checked_sub(1) {
                            Some(next) => next,
                            None => return Err(fail_stale()),
                        };
                    }
                }
                for ((_, item_key), (des_kind, _)) in desired
                    .range((field_owned.clone(), String::new())..)
                    .take_while(|((name, _), _)| name == &field_owned)
                {
                    if item_key.is_empty() {
                        continue;
                    }
                    if des_kind != "entry" || !item_key.starts_with('/') {
                        return Err(fail_stale());
                    }
                    if !previous_units.contains_key(&(field_owned.clone(), item_key.clone())) {
                        expected_len = match expected_len.checked_add(1) {
                            Some(next) => next,
                            None => return Err(fail_stale()),
                        };
                    }
                }
                if expected_len != *total_len {
                    return Err(fail_stale());
                }
            }
            PersistMetadataCollectionPatch::Vec {
                total_len,
                indices,
                truncate_tail,
            } => {
                let truncate_valid = match truncate_tail {
                    None => *total_len >= old_len,
                    Some(trunc) => {
                        trunc.expected_predecessor_generation == generation
                            && trunc.expected_old_len == old_len
                            && *total_len < old_len
                            && (*total_len..old_len).all(|ordinal| {
                                previous_units
                                    .contains_key(&(field_owned.clone(), format!("/{ordinal:020}")))
                            })
                    }
                };
                if prev_desc.kind != PersistMetadataUnitKind::Array
                    || !truncate_valid
                    || desired.get(&(field_owned.clone(), String::new()))
                        != Some(&("array".to_owned(), total_len.to_string()))
                {
                    return Err(fail_stale());
                }
                if !indices.windows(2).all(|window| window[0] < window[1])
                    || indices.iter().any(|&index| index >= *total_len)
                    || (*total_len > old_len
                        && (old_len..*total_len)
                            .any(|index| indices.binary_search(&index).is_err()))
                {
                    return Err(fail_stale());
                }
                let desired_entry_count = desired
                    .range((field_owned.clone(), String::new())..)
                    .take_while(|((name, _), _)| name == &field_owned)
                    .filter(|((_, item_key), _)| !item_key.is_empty())
                    .count();
                if desired_entry_count != indices.len() {
                    return Err(fail_stale());
                }
                for &index in indices {
                    let unit_key = (field_owned.clone(), format!("/{index:020}"));
                    if !desired
                        .get(&unit_key)
                        .is_some_and(|(kind, _)| kind == "entry")
                    {
                        return Err(fail_stale());
                    }
                }
            }
        }
        patched_field_names.insert(field_owned);
    }

    let mut non_retained_fields = BTreeSet::<String>::new();
    for field in previous_field_totals.keys() {
        if !untouched_retained.contains(field) && !patched_field_names.contains(field) {
            non_retained_fields.insert(field.clone());
        }
    }
    {
        let mut last_field: Option<&str> = None;
        for (field, _) in desired.keys() {
            if last_field == Some(field.as_str()) {
                continue;
            }
            last_field = Some(field.as_str());
            if !patched_field_names.contains(field) {
                non_retained_fields.insert(field.clone());
            }
        }
    }

    let mut next_field_totals = previous_field_totals;
    for field in &non_retained_fields {
        let mut totals = PersistMetadataFieldTotals::default();
        for (_, (_, encoded)) in desired
            .range((field.clone(), String::new())..)
            .take_while(|((name, _), _)| name == field)
        {
            #[cfg(test)]
            record_test_metadata_write_stat(|stats| stats.observation_entries_scanned += 1);
            totals.units += 1;
            totals.encoded_bytes = totals.encoded_bytes.saturating_add(encoded.len());
        }
        if totals.units == 0 {
            next_field_totals.remove(field);
        } else {
            next_field_totals.insert(field.clone(), totals);
        }
    }

    let mut to_delete = Vec::<PersistMetadataUnitKey>::new();
    let mut to_upsert = Vec::<PersistMetadataUnitKey>::new();
    for (&field, patch) in active_patches {
        #[cfg(test)]
        record_test_metadata_write_stat(|stats| stats.patch_writes += 1);
        let field_owned = field.to_owned();
        let mut totals = next_field_totals
            .get(&field_owned)
            .copied()
            .unwrap_or_default();
        match patch {
            PersistMetadataCollectionPatch::Map { removed_keys, .. } => {
                for key in removed_keys {
                    let unit_key = (field_owned.clone(), format!("/{key}"));
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| stats.entries_compared += 1);
                    if let Some(prev_summary) = previous_units.get(&unit_key) {
                        totals.units = totals.units.saturating_sub(1);
                        totals.encoded_bytes = totals
                            .encoded_bytes
                            .saturating_sub(prev_summary.encoded_bytes);
                        to_delete.push(unit_key);
                    }
                }
            }
            PersistMetadataCollectionPatch::Vec {
                total_len,
                truncate_tail: Some(trunc),
                ..
            } => {
                for ordinal in *total_len..trunc.expected_old_len {
                    let unit_key = (field_owned.clone(), format!("/{ordinal:020}"));
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| stats.entries_compared += 1);
                    if let Some(prev_summary) = previous_units.get(&unit_key) {
                        totals.units = totals.units.saturating_sub(1);
                        totals.encoded_bytes = totals
                            .encoded_bytes
                            .saturating_sub(prev_summary.encoded_bytes);
                        to_delete.push(unit_key);
                    }
                }
            }
            PersistMetadataCollectionPatch::Vec {
                truncate_tail: None,
                ..
            } => {}
        }
        for ((des_field, des_key), des_val) in desired
            .range((field_owned.clone(), String::new())..)
            .take_while(|((name, _), _)| name == &field_owned)
        {
            #[cfg(test)]
            record_test_metadata_write_stat(|stats| {
                stats.observation_entries_scanned += 1;
                stats.entries_compared += 1;
            });
            let unit_key = (des_field.clone(), des_key.clone());
            match previous_units.get(&unit_key) {
                Some(prev_summary) => {
                    if !metadata_unit_matches_previous(
                        Some(connection),
                        loaded_previous.as_ref(),
                        &mut verified_previous,
                        &unit_key,
                        prev_summary,
                        des_val,
                    )? {
                        totals.encoded_bytes = totals
                            .encoded_bytes
                            .saturating_sub(prev_summary.encoded_bytes)
                            .saturating_add(des_val.1.len());
                        to_upsert.push(unit_key);
                    }
                }
                None => {
                    totals.units += 1;
                    totals.encoded_bytes = totals.encoded_bytes.saturating_add(des_val.1.len());
                    to_upsert.push(unit_key);
                }
            }
        }
        next_field_totals.insert(field_owned, totals);
    }
    for field in &non_retained_fields {
        let mut prev_iter = previous_units
            .range((field.clone(), String::new())..)
            .take_while(|((name, _), _)| name == field)
            .peekable();
        let mut des_iter = desired
            .range((field.clone(), String::new())..)
            .take_while(|((name, _), _)| name == field)
            .peekable();
        loop {
            match (prev_iter.peek(), des_iter.peek()) {
                (Some(((_, prev_key), _)), Some(((_, des_key), _))) => {
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| stats.entries_compared += 1);
                    match prev_key.cmp(des_key) {
                        std::cmp::Ordering::Less => {
                            let ((f, k), _) = prev_iter.next().expect("peeked previous entry");
                            to_delete.push((f.clone(), k.clone()));
                        }
                        std::cmp::Ordering::Equal => {
                            let (_, prev_summary) =
                                prev_iter.next().expect("peeked previous entry");
                            let ((f, k), des_val) = des_iter.next().expect("peeked desired entry");
                            let unit_key = (f.clone(), k.clone());
                            if !metadata_unit_matches_previous(
                                Some(connection),
                                loaded_previous.as_ref(),
                                &mut verified_previous,
                                &unit_key,
                                prev_summary,
                                des_val,
                            )? {
                                to_upsert.push(unit_key);
                            }
                        }
                        std::cmp::Ordering::Greater => {
                            let ((f, k), _) = des_iter.next().expect("peeked desired entry");
                            to_upsert.push((f.clone(), k.clone()));
                        }
                    }
                }
                (Some(_), None) => {
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| stats.entries_compared += 1);
                    let ((f, k), _) = prev_iter.next().expect("peeked previous entry");
                    to_delete.push((f.clone(), k.clone()));
                }
                (None, Some(_)) => {
                    #[cfg(test)]
                    record_test_metadata_write_stat(|stats| stats.entries_compared += 1);
                    let ((f, k), _) = des_iter.next().expect("peeked desired entry");
                    to_upsert.push((f.clone(), k.clone()));
                }
                (None, None) => break,
            }
        }
    }

    let committed_obligation_units =
        if capture.is_some_and(|capture| capture.selects("engramSessionObligations")) {
            let obligations = if untouched_retained.contains("engramSessionObligations") {
                match &loaded_previous {
                    Some(loaded) => checkpoint_ledger_units(loaded)
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                    None => read_metadata_units_for_field(connection, "engramSessionObligations")?,
                }
            } else {
                checkpoint_ledger_units(&desired)
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            };
            Some(obligations)
        } else {
            None
        };

    let mut replaced_fence_fields = BTreeSet::<String>::new();
    if let Some(index) = &mut fence_index {
        let mut rebuild_failed = false;
        for field in &non_retained_fields {
            if !fence_index::is_fence_indexed_field(field) {
                continue;
            }
            replaced_fence_fields.insert(field.clone());
            index.clear_field(field);
            for (key, value) in desired
                .range((field.clone(), String::new())..)
                .take_while(|((name, _), _)| name == field)
            {
                if index.update(key, value, true).is_err() {
                    rebuild_failed = true;
                    break;
                }
            }
            if rebuild_failed {
                break;
            }
        }
        if rebuild_failed {
            fence_index = None;
        }
    }

    let mut changed = false;
    let mut observation = PersistMetadataUnitObservation::from_field_totals(&next_field_totals);
    if !to_delete.is_empty() {
        let mut delete_stmt = connection.prepare_cached(
            "DELETE FROM state_metadata_units WHERE field_name=?1 AND item_key=?2",
        )?;
        for key in to_delete {
            observation.delete(&key.0);
            let prev_summary = previous_units.get(&key).copied();
            let previous_fence_value = if fence_index.is_some()
                && fence_index::is_fence_indexed_field(&key.0)
                && !replaced_fence_fields.contains(&key.0)
                && let Some(prev) = prev_summary
            {
                if key.1.is_empty() {
                    if prev.kind != PersistMetadataUnitKind::Array {
                        fence_index = None;
                    }
                    None
                } else {
                    let stored = match &loaded_previous {
                        Some(loaded) => loaded.get(&key).cloned(),
                        None => {
                            read_verified_previous_unit(connection, &mut verified_previous, &key)?
                                .cloned()
                        }
                    };
                    if stored.is_none() {
                        fence_index = None;
                    }
                    stored
                }
            } else {
                None
            };
            delete_stmt.execute(rusqlite::params![&key.0, &key.1])?;
            if cold_history_index_synced
                && let Some(cold_field) = ColdHistoryField::from_str(&key.0)
            {
                delete_cold_history_index_entry_in_tx(connection, cold_field, &key.1)?;
            }
            previous_units.remove(&key);
            if let Some(previous) = previous_fence_value
                && fence_index
                    .as_mut()
                    .is_some_and(|index| index.update(&key, &previous, false).is_err())
            {
                fence_index = None;
            }
            changed = true;
        }
    }
    if !to_upsert.is_empty() {
        let mut upsert_stmt = connection.prepare_cached(
            "INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES(?1,?2,?3,?4)
             ON CONFLICT(field_name,item_key) DO UPDATE SET kind=excluded.kind,value_json=excluded.value_json",
        )?;
        for key in to_upsert {
            let value = desired
                .remove(&key)
                .expect("upserted metadata unit must exist in desired");
            let summary = PersistMetadataUnitSummary::from_unit(&key, &value);
            observation.upsert(&key.0, value.1.len());
            let prev_summary = previous_units.get(&key).copied();
            let update_fence_index = fence_index.is_some()
                && fence_index::is_fence_indexed_field(&key.0)
                && !replaced_fence_fields.contains(&key.0);
            let previous_fence_value = if update_fence_index && let Some(prev) = prev_summary {
                if key.1.is_empty() {
                    if prev.kind != PersistMetadataUnitKind::Array {
                        fence_index = None;
                    }
                    None
                } else {
                    let stored = match &loaded_previous {
                        Some(loaded) => loaded.get(&key).cloned(),
                        None => {
                            read_verified_previous_unit(connection, &mut verified_previous, &key)?
                                .cloned()
                        }
                    };
                    if stored.is_none() {
                        fence_index = None;
                    }
                    stored
                }
            } else {
                None
            };
            upsert_stmt.execute(rusqlite::params![&key.0, &key.1, &value.0, &value.1])?;
            if cold_history_index_synced
                && let Some(cold_field) = ColdHistoryField::from_str(&key.0)
                && !key.1.is_empty()
                && let ColdHistoryIndexUpsertOutcome::Unindexable(reason) =
                    upsert_cold_history_index_entry_in_tx(
                        connection, cold_field, &key.1, &value.0, &value.1,
                    )?
            {
                eprintln!(
                    "persist> invalidating cold-history derived index on unindexable unit `{}` `{}`: {reason}",
                    key.0, key.1
                );
                invalidate_cold_history_index_in_tx(connection)?;
                cold_history_index_synced = false;
            }
            if update_fence_index && let Some(index) = &mut fence_index {
                let updated = previous_fence_value
                    .as_ref()
                    .map_or(Ok(()), |previous| index.update(&key, previous, false))
                    .and_then(|()| index.update(&key, &value, true));
                if updated.is_err() {
                    fence_index = None;
                }
            }
            previous_units.insert(key, summary);
            changed = true;
        }
    }
    let generation = if changed || coupled_changes {
        let next = generation
            .checked_add(1)
            .ok_or_else(|| anyhow!("metadata generation exhausted"))?;
        connection.execute(
            "INSERT INTO meta(key,value) VALUES('metadata_units_generation',?1)
            ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [next.to_string()],
        )?;
        if cold_history_index_synced {
            write_cold_history_index_generation(connection, next)?;
        }
        next
    } else {
        generation
    };
    Ok(PersistMetadataWriteResult {
        cache: PersistMetadataUnitCache {
            generation,
            units: previous_units,
            field_totals: next_field_totals,
            checkpoint_index,
            deferred_checkpoint_ledger,
            changed_checkpoint_owners,
            fence_index,
            fence_metadata_version: None,
            cold_history_index_synced,
        },
        committed_obligation_units,
    })
}

// All supported storage and semantic floors migrate in one immediate
// transaction, including the strict metadata-unit and obligation contracts.
#[cfg(test)]
pub(crate) fn migrate_metadata_units(connection: &rusqlite::Connection) -> Result<()> {
    prepare_sqlite_obligation_reader_floor(connection, false).map(|_| ())
}
fn legacy_metadata_units_to_value(mut units: PersistMetadataUnits) -> Result<Value> {
    // Units-1 had no tail count. Validate all information it did retain; its
    // absent trailing members cannot be reconstructed from stale app_state.
    for field in [
        "nextSessionNumber",
        "nextMessageNumber",
        "projects",
        "sessions",
    ] {
        if !units.contains_key(&(field.to_owned(), String::new())) {
            return Err(anyhow!("missing required units-1 descriptor `{field}`"));
        }
    }
    let mut counts = BTreeMap::<String, usize>::new();
    for (field, key) in units.keys() {
        if !key.is_empty() {
            *counts.entry(field.clone()).or_default() += 1;
        }
        if !METADATA_UNIT_PREDECESSOR_FIELDS.contains(&field.as_str()) {
            return Err(anyhow!("unsupported units-1 metadata field `{field}`"));
        }
    }
    for ((field, key), (kind, encoded)) in &mut units {
        if key.is_empty() && (kind == "array" || kind == "object") {
            if encoded != "null" {
                return Err(anyhow!("invalid units-1 collection descriptor"));
            }
            *encoded = counts.get(field).copied().unwrap_or(0).to_string();
        }
    }
    metadata_units_to_value(&units)
}
