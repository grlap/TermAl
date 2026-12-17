//! Map the fence's semantic selectors to existing metadata array ordinals.
//! The rows at those ordinals remain the source of durable content.

#[cfg(test)]
use super::TEST_METADATA_UNIT_TAG_OVERRIDE;
use super::{
    FNV1A_OFFSET_BASIS, FNV1A_PRIME, PersistMetadataUnitKey, PersistMetadataUnitValue,
    PersistMetadataUnits,
};
use crate::engram::host_adapter::EngramAuthorityStoreKey;
use crate::engram::named_root::{
    EngramNamedRootJournal, EngramNamedRootReleaseAudit, EngramWorkNamingHistory,
};
use crate::engram::source::EngramWorkSourceRoot;
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};

const HISTORY: &str = "engramWorkNamingHistory";
const ROOTS: &str = "engramWorkSourceRoots";
const JOURNALS: &str = "engramNamedRootJournal";
const RELEASES: &str = "engramNamedRootReleaseAudit";
const SIGHTINGS: &str = "engramSourceSightings";
const FENCE_INDEXED_FIELDS: [&str; 5] = [HISTORY, ROOTS, JOURNALS, RELEASES, SIGHTINGS];

type Addresses = BTreeSet<String>;
type WorkKey = (EngramAuthorityStoreKey, String);

struct Fnv1aHasher(u64);

impl Fnv1aHasher {
    fn new() -> Self {
        Self(FNV1A_OFFSET_BASIS)
    }
}

impl Hasher for Fnv1aHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(FNV1A_PRIME);
        }
    }
}

fn sighting_value_tag(value: &Value) -> u64 {
    #[cfg(test)]
    if let Some(forced) = TEST_METADATA_UNIT_TAG_OVERRIDE.with(|cell| cell.get()) {
        return forced;
    }
    let mut hasher = Fnv1aHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

pub(super) fn is_fence_indexed_field(field: &str) -> bool {
    FENCE_INDEXED_FIELDS.contains(&field)
}

#[derive(Default)]
pub(crate) struct PersistFenceMetadataIndex {
    // Partitioned by field so replacing `roots` or `journals` clears only its
    // own map in O(field) without traversing unrelated retained `history`.
    history: HashMap<WorkKey, Addresses>,
    roots: HashMap<WorkKey, Addresses>,
    journals: HashMap<WorkKey, Addresses>,
    release: HashMap<String, Addresses>,
    // Stores only a compact 64-bit tag per sighting, never a parsed `Value`
    // payload copy. Lookups return every candidate ordinal in the tag bucket so
    // the fence verifies exact equality against the durable SQLite row(s).
    sighting: HashMap<u64, Addresses>,
}

pub(crate) enum PersistFenceMetadataKey<'a> {
    Work(&'a EngramAuthorityStoreKey, &'a str),
    Release(&'a EngramNamedRootReleaseAudit),
    Sighting(&'a Value),
}

impl PersistFenceMetadataIndex {
    /// Builds the compact fence index directly from the transient loaded units
    /// already read in the current transaction (zero extra SQLite reads). An
    /// unindexable image keeps the full fence fallback path.
    pub(super) fn from_units(units: &PersistMetadataUnits) -> Result<Self> {
        let mut index = Self::default();
        for field in FENCE_INDEXED_FIELDS {
            for (key, value) in units
                .range((field.to_owned(), String::new())..)
                .take_while(|((name, _), _)| name == field)
            {
                index.update(key, value, true)?;
            }
        }
        Ok(index)
    }

    #[cfg(test)]
    pub(super) fn retained_payload_bytes(&self) -> usize {
        // Exhaustively destructure every field so adding a JSON/Value payload
        // field to `PersistFenceMetadataIndex` fails to compile until accounted.
        let Self {
            history,
            roots,
            journals,
            release,
            sighting,
        } = self;
        let _history: &HashMap<WorkKey, Addresses> = history;
        let _roots: &HashMap<WorkKey, Addresses> = roots;
        let _journals: &HashMap<WorkKey, Addresses> = journals;
        let _release: &HashMap<String, Addresses> = release;
        let _sighting: &HashMap<u64, Addresses> = sighting;
        0
    }

    pub(super) fn clear_field(&mut self, field: &str) {
        match field {
            HISTORY => self.history.clear(),
            ROOTS => self.roots.clear(),
            JOURNALS => self.journals.clear(),
            RELEASES => self.release.clear(),
            SIGHTINGS => self.sighting.clear(),
            _ => {}
        }
    }

    pub(super) fn update(
        &mut self,
        (field, ordinal): &PersistMetadataUnitKey,
        (kind, encoded): &PersistMetadataUnitValue,
        insert: bool,
    ) -> Result<()> {
        let field = match field.as_str() {
            HISTORY => HISTORY,
            ROOTS => ROOTS,
            JOURNALS => JOURNALS,
            RELEASES => RELEASES,
            SIGHTINGS => SIGHTINGS,
            _ => return Ok(()),
        };
        if ordinal.is_empty() {
            if kind != "array" {
                bail!("invalid fence metadata array descriptor for `{field}`");
            }
            return Ok(());
        }
        if kind != "entry" {
            bail!("invalid fence metadata entry for `{field}`");
        }
        match field {
            HISTORY => {
                let row: EngramWorkNamingHistory = serde_json::from_str(encoded)?;
                revise(&mut self.history, (row.store, row.work_id), ordinal, insert);
            }
            ROOTS => {
                let row: EngramWorkSourceRoot = serde_json::from_str(encoded)?;
                revise(&mut self.roots, (row.store, row.work_id), ordinal, insert);
            }
            JOURNALS => {
                let row: EngramNamedRootJournal = serde_json::from_str(encoded)?;
                for work in row.work_ids() {
                    revise(
                        &mut self.journals,
                        (row.store.clone(), work.to_owned()),
                        ordinal,
                        insert,
                    );
                }
            }
            RELEASES => {
                let row: EngramNamedRootReleaseAudit = serde_json::from_str(encoded)?;
                revise(&mut self.release, row.id, ordinal, insert);
            }
            SIGHTINGS => {
                let row: Value = serde_json::from_str(encoded)?;
                revise(
                    &mut self.sighting,
                    sighting_value_tag(&row),
                    ordinal,
                    insert,
                );
            }
            _ => unreachable!("unindexed metadata field"),
        }
        Ok(())
    }

    pub(super) fn entries<'a>(
        &'a self,
        field: &str,
        key: &PersistFenceMetadataKey<'_>,
    ) -> Result<impl Iterator<Item = &'a str>> {
        let limit = match (field, key) {
            (HISTORY | ROOTS, PersistFenceMetadataKey::Work(..)) => 1,
            _ => usize::MAX,
        };
        Ok(self
            .addresses(field, key)?
            .into_iter()
            .flatten()
            .take(limit)
            .map(String::as_str))
    }

    fn addresses(
        &self,
        field: &str,
        key: &PersistFenceMetadataKey<'_>,
    ) -> Result<Option<&Addresses>> {
        Ok(match (field, key) {
            (HISTORY, PersistFenceMetadataKey::Work(store, work)) => {
                self.history.get(&((*store).clone(), (*work).to_owned()))
            }
            (ROOTS, PersistFenceMetadataKey::Work(store, work)) => {
                self.roots.get(&((*store).clone(), (*work).to_owned()))
            }
            (JOURNALS, PersistFenceMetadataKey::Work(store, work)) => {
                self.journals.get(&((*store).clone(), (*work).to_owned()))
            }
            (ROOTS, PersistFenceMetadataKey::Release(audit)) => self.roots.get(&(
                audit.selection.store.clone(),
                audit.selection.work_id.clone(),
            )),
            (RELEASES, PersistFenceMetadataKey::Release(audit)) => self.release.get(&audit.id),
            (SIGHTINGS, PersistFenceMetadataKey::Sighting(owner)) => {
                self.sighting.get(&sighting_value_tag(owner))
            }
            _ => bail!("no fence metadata selector for `{field}`"),
        })
    }
}

fn revise<K: Eq + Hash>(map: &mut HashMap<K, Addresses>, key: K, ordinal: &str, insert: bool) {
    if insert {
        map.entry(key).or_default().insert(ordinal.to_owned());
    } else if let std::collections::hash_map::Entry::Occupied(mut entry) = map.entry(key) {
        entry.get_mut().remove(ordinal);
        if entry.get().is_empty() {
            entry.remove();
        }
    }
}
