//! Map the fence's semantic selectors to existing metadata array ordinals.
//! The rows at those ordinals remain the source of durable content.

use super::{PersistMetadataUnitKey, PersistMetadataUnitValue, PersistMetadataUnits};
use crate::engram::host_adapter::EngramAuthorityStoreKey;
use crate::engram::named_root::{
    EngramNamedRootJournal, EngramNamedRootReleaseAudit, EngramWorkNamingHistory,
};
use crate::engram::source::EngramWorkSourceRoot;
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;

const HISTORY: &str = "engramWorkNamingHistory";
const ROOTS: &str = "engramWorkSourceRoots";
const JOURNALS: &str = "engramNamedRootJournal";
const RELEASES: &str = "engramNamedRootReleaseAudit";
const SIGHTINGS: &str = "engramSourceSightings";

type Addresses = BTreeSet<String>;
type WorkKey = (String, EngramAuthorityStoreKey, String);

#[derive(Default)]
pub(crate) struct PersistFenceMetadataIndex {
    work: HashMap<WorkKey, Addresses>,
    release: HashMap<String, Addresses>,
    sighting: HashMap<Value, Addresses>,
}

pub(crate) enum PersistFenceMetadataKey<'a> {
    Work(&'a EngramAuthorityStoreKey, &'a str),
    Release(&'a EngramNamedRootReleaseAudit),
    Sighting(&'a Value),
}

impl PersistFenceMetadataIndex {
    /// The cold writer already validates descriptors, ordinals and JSON for the
    /// loaded units. Check that the indexed rows also deserialize as the types
    /// used by the full fence projection. An unindexable image keeps that path.
    pub(super) fn from_units(units: &PersistMetadataUnits) -> Result<Self> {
        let mut index = Self::default();
        for field in [HISTORY, ROOTS, JOURNALS, RELEASES, SIGHTINGS] {
            for (key, value) in units
                .range((field.to_owned(), String::new())..)
                .take_while(|((name, _), _)| name == field)
            {
                index.update(key, value, true)?;
            }
        }
        Ok(index)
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
                revise(
                    &mut self.work,
                    (field.to_owned(), row.store, row.work_id),
                    ordinal,
                    insert,
                );
            }
            ROOTS => {
                let row: EngramWorkSourceRoot = serde_json::from_str(encoded)?;
                revise(
                    &mut self.work,
                    (field.to_owned(), row.store, row.work_id),
                    ordinal,
                    insert,
                );
            }
            JOURNALS => {
                let row: EngramNamedRootJournal = serde_json::from_str(encoded)?;
                for work in row.work_ids() {
                    revise(
                        &mut self.work,
                        (field.to_owned(), row.store.clone(), work.to_owned()),
                        ordinal,
                        insert,
                    );
                }
            }
            RELEASES => {
                let row: EngramNamedRootReleaseAudit = serde_json::from_str(encoded)?;
                revise(&mut self.release, row.id, ordinal, insert);
            }
            SIGHTINGS => revise(
                &mut self.sighting,
                serde_json::from_str(encoded)?,
                ordinal,
                insert,
            ),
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
            (HISTORY | ROOTS, PersistFenceMetadataKey::Work(..))
            | (SIGHTINGS, PersistFenceMetadataKey::Sighting(_)) => 1,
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
            (HISTORY | ROOTS | JOURNALS, PersistFenceMetadataKey::Work(store, work)) => self
                .work
                .get(&(field.to_owned(), (*store).clone(), (*work).to_owned())),
            (ROOTS, PersistFenceMetadataKey::Release(audit)) => self.work.get(&(
                ROOTS.to_owned(),
                audit.selection.store.clone(),
                audit.selection.work_id.clone(),
            )),
            (RELEASES, PersistFenceMetadataKey::Release(audit)) => self.release.get(&audit.id),
            (SIGHTINGS, PersistFenceMetadataKey::Sighting(owner)) => self.sighting.get(*owner),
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
