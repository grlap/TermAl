// Metadata is stored as independent root fields and collection entries. A
// session transaction writes its counters and changed entries, never app_state.
// The old metadata image is retained only as migration/rollback provenance.

#[cfg(test)]
use crate::persist::prepare_sqlite_obligation_reader_floor;
use crate::persist::{
    PersistCheckpointMirrorIndex, SerializedPersistedSession, checkpoint_write_cut_index,
};
use crate::persist_import_reconciliation::{
    engram_import_reconciliation_writer_floor, validate_metadata_unit_inventory_for_store,
};
use crate::persist_observer::PersistMetadataUnitObservation;
use crate::persisted_state::PersistedState;
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub(crate) type PersistMetadataUnitKey = (String, String);
pub(crate) type PersistMetadataUnitValue = (String, String);
pub(crate) type PersistMetadataUnits = BTreeMap<PersistMetadataUnitKey, PersistMetadataUnitValue>;

#[path = "persist_metadata_tracking.rs"]
mod persist_metadata_tracking;
pub(crate) use persist_metadata_tracking::{
    PersistMetadataStamp, PersistMetadataWatermarks, PersistTracked,
};

#[derive(Clone)]
pub(crate) struct PersistMetadataCollectionCapture {
    pub(crate) watermarks: Arc<Mutex<PersistMetadataWatermarks>>,
    pub(crate) selected: PersistMetadataWatermarks,
    pub(crate) omitted: BTreeSet<&'static str>,
    pub(crate) image_stamps: PersistMetadataWatermarks,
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
    pub(crate) collections: Option<PersistMetadataCollectionCapture>,
}

impl PersistMetadataCapture {
    pub(crate) fn omits(&self, field: &str) -> bool {
        self.collections
            .as_ref()
            .is_some_and(|capture| capture.omitted.contains(field))
    }
    pub(crate) fn new(known: Arc<std::sync::atomic::AtomicU64>) -> Self {
        let predecessor = known.load(std::sync::atomic::Ordering::Acquire);
        Self {
            known,
            predecessor,
            applied: Arc::default(),
            collections: None,
        }
    }

    pub(crate) fn verify(&self, generation: u64) -> Result<()> {
        if generation != self.predecessor {
            return Err(PersistMetadataSnapshotStale.into());
        }
        Ok(())
    }

    pub(crate) fn committed(&self, generation: u64) {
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
                        watermarks.remove(field);
                    } else if let Some(stamp) = capture.selected.get(field) {
                        watermarks.insert(field, stamp.clone());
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

pub(crate) const SQLITE_METADATA_UNITS_SCHEMA: &str = "
    CREATE TABLE state_metadata_units (
      field_name TEXT NOT NULL,
      item_key TEXT NOT NULL,
      kind TEXT NOT NULL,
      value_json TEXT NOT NULL,
      PRIMARY KEY(field_name, item_key)
    ) WITHOUT ROWID;
";

pub(crate) struct PersistMetadataUnitCache {
    pub(crate) generation: u64,
    pub(crate) units: PersistMetadataUnits,
    // Derived from the exact encoded ledger unit, never an authority source.
    pub(crate) checkpoint_index: Option<Arc<PersistCheckpointMirrorIndex>>,
    pub(super) changed_checkpoint_owners: BTreeSet<String>,
}

#[path = "persist_metadata_units_codec.rs"]
mod persist_metadata_units_codec;
pub(crate) use persist_metadata_units_codec::*;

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

pub(crate) fn write_metadata_units(
    connection: &rusqlite::Connection,
    mut desired: PersistMetadataUnits,
    cached: Option<&PersistMetadataUnitCache>,
    sessions: &[SerializedPersistedSession],
    capture: Option<&PersistMetadataCapture>,
    coupled_changes: bool,
) -> Result<PersistMetadataUnitCache> {
    let generation = metadata_unit_generation(connection)?;
    if let Some(capture) = capture {
        capture.verify(generation)?;
    }
    let loaded;
    let previous = if let Some(cache) = cached.filter(|cache| cache.generation == generation) {
        &cache.units
    } else {
        loaded = read_metadata_units_unchecked(connection)?;
        if capture.is_some() && loaded.is_empty() && !metadata_units_are_uninitialized(connection)?
        {
            return Err(anyhow!(
                "missing metadata authority in an initialized store"
            ));
        }
        if capture.is_some() && (!loaded.is_empty() || generation != 0) {
            validate_metadata_unit_inventory_for_store(connection, &loaded)?;
            metadata_units_to_value(&loaded)?;
        }
        &loaded
    };
    engram_import_reconciliation_writer_floor(connection, previous, &mut desired)?;
    if let Some(collections) = capture.and_then(|capture| capture.collections.as_ref()) {
        let omitted = collections
            .omitted
            .iter()
            .copied()
            .filter(|field| !desired.contains_key(&(field.to_string(), String::new())))
            .collect::<BTreeSet<_>>();
        // Reuse only the exact verified durable predecessor. These encoded
        // units stay in the existing writer cache, outside StateInner.
        for ((field, key), value) in previous {
            if omitted.contains(field.as_str()) {
                desired.insert((field.clone(), key.clone()), value.clone());
            }
        }
    }
    // Preserve consumed identities even when a full snapshot was captured
    // before a newer record was materialized, or a session has been deleted.
    for name in ["revision", "nextSessionNumber", "nextMessageNumber"] {
        let next = metadata_counter(&desired, name)?.max(metadata_counter(previous, name)?);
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
    let mut changed = false;
    let mut observation = PersistMetadataUnitObservation::new(&desired);
    for (field, key) in previous.keys() {
        if !desired.contains_key(&(field.clone(), key.clone())) {
            observation.delete(field);
            connection.execute(
                "DELETE FROM state_metadata_units WHERE field_name=?1 AND item_key=?2",
                rusqlite::params![field, key],
            )?;
            changed = true;
        }
    }
    for ((field, key), (kind, encoded)) in &desired {
        if previous
            .get(&(field.clone(), key.clone()))
            .is_some_and(|(old_kind, old_encoded)| old_kind == kind && old_encoded == encoded)
        {
            continue;
        }
        observation.upsert(field, encoded.len());
        connection.execute(
            "INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES(?1,?2,?3,?4)
             ON CONFLICT(field_name,item_key) DO UPDATE SET kind=excluded.kind,value_json=excluded.value_json",
            rusqlite::params![field, key, kind, encoded])?;
        changed = true;
    }
    let (checkpoint_index, changed_checkpoint_owners) = checkpoint_write_cut_index(
        previous,
        &desired,
        cached.filter(|cache| cache.generation == generation),
    )?;
    let generation = if changed || coupled_changes {
        let next = generation
            .checked_add(1)
            .ok_or_else(|| anyhow!("metadata generation exhausted"))?;
        connection.execute(
            "INSERT INTO meta(key,value) VALUES('metadata_units_generation',?1)
            ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [next.to_string()],
        )?;
        next
    } else {
        generation
    };
    Ok(PersistMetadataUnitCache {
        generation,
        units: desired,
        checkpoint_index,
        changed_checkpoint_owners,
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
