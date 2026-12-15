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
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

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
