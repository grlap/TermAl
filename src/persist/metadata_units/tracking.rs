// Runtime-only mutation stamps for the existing metadata-unit capture owner.
// The payload is private to this module: obtaining any mutable borrow stamps
// it, including take/swap through DerefMut. Whole-wrapper moves are detected
// by the field's separately committed identity, never by generation alone.
//
// Owns PersistTracked, PersistMetadataStamp and PersistMetadataWatermarks. Does
// not own the captures that read the stamps, which stay in
// persist/metadata_units/mod.rs. A child module of persist/metadata_units/mod.rs; it was
// an inline module in a file that persist/metadata_units/mod.rs included.

use std::borrow::Borrow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const DIRTY_INDEX_LOG_CAPACITY: usize = 64;

static NEXT_DIRTY_INDEX_LOG_ID: AtomicU64 = AtomicU64::new(1);

fn next_dirty_index_log_id() -> u64 {
    NEXT_DIRTY_INDEX_LOG_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirtyIndexEpoch {
    pub(crate) log_id: u64,
    pub(crate) epoch: u64,
    pub(crate) overflow_epoch: u64,
}

#[derive(Debug)]
pub(crate) struct DirtyIndexLog {
    log_id: u64,
    epoch: u64,
    overflow_epoch: u64,
    entries: VecDeque<(u64, usize)>,
}

impl Default for DirtyIndexLog {
    fn default() -> Self {
        Self {
            log_id: next_dirty_index_log_id(),
            epoch: 0,
            overflow_epoch: 0,
            entries: VecDeque::new(),
        }
    }
}

impl Clone for DirtyIndexLog {
    fn clone(&self) -> Self {
        Self {
            log_id: next_dirty_index_log_id(),
            epoch: self.epoch,
            overflow_epoch: self.overflow_epoch,
            entries: self.entries.clone(),
        }
    }
}

impl DirtyIndexLog {
    pub(crate) fn record(&mut self, index: usize) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.entries.len() >= DIRTY_INDEX_LOG_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back((self.epoch, index));
    }

    pub(crate) fn mark_overflow(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.overflow_epoch = self.overflow_epoch.wrapping_add(1);
        self.entries.clear();
    }

    pub(crate) fn epoch(&self) -> DirtyIndexEpoch {
        DirtyIndexEpoch {
            log_id: self.log_id,
            epoch: self.epoch,
            overflow_epoch: self.overflow_epoch,
        }
    }

    /// Returns:
    /// - `Ok(None)` when zero mutations occurred since `since`,
    /// - `Ok(Some(indices))` with the sorted, deduplicated touched indices
    ///   when all mutations since `since` remain in the bounded ring,
    /// - `Err(())` when the vec was replaced, an overflow/structural mutation
    ///   occurred, or mutations wrapped off the front of the ring.
    pub(crate) fn indices_since(&self, since: DirtyIndexEpoch) -> Result<Option<Vec<usize>>, ()> {
        if since.log_id != self.log_id || since.overflow_epoch != self.overflow_epoch {
            return Err(());
        }
        if since.epoch == self.epoch {
            return Ok(None);
        }
        let delta = self.epoch.wrapping_sub(since.epoch);
        if delta as usize > self.entries.len() {
            return Err(());
        }
        let Some(&(oldest_epoch, _)) = self.entries.front() else {
            return Err(());
        };
        if self.epoch.wrapping_sub(oldest_epoch).saturating_add(1) < delta {
            return Err(());
        }
        let mut out = BTreeSet::new();
        for &(entry_epoch, index) in &self.entries {
            let offset = entry_epoch.wrapping_sub(since.epoch);
            if offset > 0 && offset <= delta {
                out.insert(index);
            }
        }
        Ok(Some(out.into_iter().collect()))
    }
}

/// A `PersistTracked<Vec<T>>` wrapper that records appended and single-index
/// mutated ordinals in a bounded `DirtyIndexLog`. Single-entry updates
/// (`push`, `get_mut`, `find_mut`, `IndexMut`) record only the touched ordinal
/// so delta capture clones and serializes only dirty entries. Structural or
/// unkeyed mutations through `DerefMut` (`insert`, `remove`, `retain`, `clear`,
/// `truncate`, `&mut *vec`) conservatively mark overflow and fall back to a
/// full collection capture.
pub(crate) struct PersistTrackedVec<T> {
    rows: PersistTracked<Vec<T>>,
    dirty: DirtyIndexLog,
}

impl<T> PersistTrackedVec<T> {
    pub(crate) fn stamp(&self) -> PersistMetadataStamp {
        self.rows.stamp()
    }

    pub(crate) fn dirty_epoch(&self) -> DirtyIndexEpoch {
        self.dirty.epoch()
    }

    pub(crate) fn dirty_indices_since(
        &self,
        since: DirtyIndexEpoch,
    ) -> Result<Option<Vec<usize>>, ()> {
        self.dirty.indices_since(since)
    }

    pub(crate) fn push(&mut self, value: T) {
        let index = self.rows.len();
        self.dirty.record(index);
        self.rows.push(value);
    }

    pub(crate) fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        if index >= self.rows.len() {
            return None;
        }
        self.dirty.record(index);
        self.rows.get_mut(index)
    }

    /// Finds the first matching element immutably and only marks that single
    /// ordinal dirty (and bumps the collection stamp) when a match exists.
    pub(crate) fn find_mut(&mut self, mut predicate: impl FnMut(&T) -> bool) -> Option<&mut T> {
        let index = self.rows.iter().position(|item| predicate(item))?;
        self.get_mut(index)
    }
}

impl<T> Default for PersistTrackedVec<T> {
    fn default() -> Self {
        Self {
            rows: PersistTracked::default(),
            dirty: DirtyIndexLog::default(),
        }
    }
}

impl<T: Clone> Clone for PersistTrackedVec<T> {
    fn clone(&self) -> Self {
        Self {
            rows: self.rows.snapshot_clone(),
            dirty: self.dirty.clone(),
        }
    }
}

impl<T> From<Vec<T>> for PersistTrackedVec<T> {
    fn from(value: Vec<T>) -> Self {
        Self {
            rows: value.into(),
            dirty: DirtyIndexLog::default(),
        }
    }
}

impl<T> From<PersistTracked<Vec<T>>> for PersistTrackedVec<T> {
    fn from(rows: PersistTracked<Vec<T>>) -> Self {
        Self {
            rows,
            dirty: DirtyIndexLog::default(),
        }
    }
}

impl<T> FromIterator<T> for PersistTrackedVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Vec::from_iter(iter).into()
    }
}

impl<T> IntoIterator for PersistTrackedVec<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a PersistTrackedVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut PersistTrackedVec<T> {
    type Item = &'a mut T;
    type IntoIter = std::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.deref_mut().iter_mut()
    }
}

impl<T> Deref for PersistTrackedVec<T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl<T> DerefMut for PersistTrackedVec<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.dirty.mark_overflow();
        &mut self.rows
    }
}

impl<T> Index<usize> for PersistTrackedVec<T> {
    type Output = T;
    fn index(&self, index: usize) -> &Self::Output {
        &self.rows[index]
    }
}

impl<T> IndexMut<usize> for PersistTrackedVec<T> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        assert!(
            index < self.rows.len(),
            "index out of bounds: the len is {} but the index is {index}",
            self.rows.len()
        );
        self.dirty.record(index);
        &mut self.rows[index]
    }
}

impl<T: serde::Serialize> serde::Serialize for PersistTrackedVec<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.rows.serialize(serializer)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for PersistTrackedVec<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<T>::deserialize(deserializer).map(Self::from)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for PersistTrackedVec<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.rows.fmt(f)
    }
}

impl<T: PartialEq> PartialEq for PersistTrackedVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.rows == other.rows
    }
}

impl<T: Eq> Eq for PersistTrackedVec<T> {}

impl<T: PartialEq> PartialEq<Vec<T>> for PersistTrackedVec<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.rows == *other
    }
}

impl<T: PartialEq> PartialEq<PersistTracked<Vec<T>>> for PersistTrackedVec<T> {
    fn eq(&self, other: &PersistTracked<Vec<T>>) -> bool {
        self.rows == *other
    }
}

impl<T: PartialEq> PartialEq<PersistTrackedVec<T>> for PersistTracked<Vec<T>> {
    fn eq(&self, other: &PersistTrackedVec<T>) -> bool {
        *self == other.rows
    }
}

pub(crate) enum PersistMapUpdateOutcome<V, R> {
    Missing,
    Unchanged(R),
    Changed { previous: V, result: R },
}

#[derive(Clone, Debug)]
pub(crate) struct PersistMetadataStamp {
    identity: Arc<()>,
    generation: u64,
}

impl PersistMetadataStamp {
    pub(crate) fn same_container(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
    }
}

impl PartialEq for PersistMetadataStamp {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity) && self.generation == other.generation
    }
}
impl Eq for PersistMetadataStamp {}

pub(crate) type PersistMetadataWatermarks = BTreeMap<&'static str, PersistMetadataStamp>;

pub(crate) struct PersistTracked<T> {
    value: T,
    stamp: PersistMetadataStamp,
}

impl<T> PersistTracked<T> {
    pub(crate) fn stamp(&self) -> PersistMetadataStamp {
        self.stamp.clone()
    }

    fn bump_stamp(&mut self) {
        self.stamp.generation = self
            .stamp
            .generation
            .checked_add(1)
            .expect("metadata collection mutation generation exhausted");
    }

    pub(crate) fn snapshot_clone(&self) -> Self
    where
        T: Clone,
    {
        Self {
            value: self.value.clone(),
            stamp: self.stamp.clone(),
        }
    }
}

impl<K: Ord, V> PersistTracked<BTreeMap<K, V>> {
    /// Inserts or replaces one map entry and stamps only when the key is new
    /// or the incoming row differs from the stored row. Equality is checked
    /// here so callers cannot report an unchanged entry by mistake.
    pub(crate) fn insert_if_changed(
        &mut self,
        key: K,
        value: V,
        on_change: impl FnOnce(&K, Option<&V>, &V),
    ) -> (bool, Option<V>)
    where
        V: PartialEq,
    {
        match self.value.entry(key) {
            Entry::Occupied(mut entry) => {
                if *entry.get() == value {
                    return (false, Some(value));
                }
                on_change(entry.key(), Some(entry.get()), &value);
                let previous = entry.insert(value);
                self.bump_stamp();
                (true, Some(previous))
            }
            Entry::Vacant(entry) => {
                on_change(entry.key(), None, &value);
                entry.insert(value);
                self.bump_stamp();
                (true, None)
            }
        }
    }

    /// Removes one map entry and stamps only when the key was present.
    pub(crate) fn remove_if_present<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let removed = self.value.remove(key)?;
        self.bump_stamp();
        Some(removed)
    }

    /// Looks up one map entry without stamping, runs `mutate` on a private
    /// clone of that row, and installs the clone plus a single stamp only when
    /// the result differs from the stored row. Unwinding leaves both the map
    /// and its stamp untouched.
    pub(crate) fn update_if_changed<Q, R>(
        &mut self,
        key: &Q,
        mutate: impl FnOnce(&mut V) -> R,
    ) -> PersistMapUpdateOutcome<V, R>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
        V: Clone + PartialEq,
    {
        let Some(stored) = self.value.get_mut(key) else {
            return PersistMapUpdateOutcome::Missing;
        };
        let mut candidate = stored.clone();
        let result = mutate(&mut candidate);
        if candidate == *stored {
            return PersistMapUpdateOutcome::Unchanged(result);
        }
        let previous = std::mem::replace(stored, candidate);
        self.bump_stamp();
        PersistMapUpdateOutcome::Changed { previous, result }
    }
}

impl<T> From<T> for PersistTracked<T> {
    fn from(value: T) -> Self {
        Self {
            value,
            stamp: PersistMetadataStamp {
                identity: Arc::new(()),
                generation: 0,
            },
        }
    }
}

impl<T: Default> Default for PersistTracked<T> {
    fn default() -> Self {
        T::default().into()
    }
}

impl<T> Deref for PersistTracked<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for PersistTracked<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.bump_stamp();
        &mut self.value
    }
}

impl<A, T: FromIterator<A>> FromIterator<A> for PersistTracked<T> {
    fn from_iter<I: IntoIterator<Item = A>>(iter: I) -> Self {
        T::from_iter(iter).into()
    }
}

impl<T: IntoIterator> IntoIterator for PersistTracked<T> {
    type Item = T::Item;
    type IntoIter = T::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        self.value.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a PersistTracked<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        (&self.value).into_iter()
    }
}

impl<'a, T> IntoIterator for &'a mut PersistTracked<T>
where
    &'a mut T: IntoIterator,
{
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        self.deref_mut().into_iter()
    }
}

impl<T: serde::Serialize> serde::Serialize for PersistTracked<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(serializer)
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for PersistTracked<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::from)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for PersistTracked<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.value.fmt(f)
    }
}

impl<T: PartialEq> PartialEq for PersistTracked<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}
impl<T: Eq> Eq for PersistTracked<T> {}
impl<T: PartialEq> PartialEq<T> for PersistTracked<T> {
    fn eq(&self, other: &T) -> bool {
        self.value == *other
    }
}
