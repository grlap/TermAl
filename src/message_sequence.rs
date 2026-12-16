#[cfg(test)]
use crate::wire::Message;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;

const SHARED_SEQUENCE_DIRTY_LOG_LIMIT: usize = 64;

/// Exact identity and mutation stamp of a `SharedSequence`, allowing O(1)
/// unchanged checks and bounded dirty-index inspection via
/// `SharedSequence::dirty_indices_since`.
#[derive(Clone, Debug)]
pub(crate) struct SequenceStamp {
    identity: Arc<()>,
    structural_generation: u64,
    generation: u64,
}

impl SequenceStamp {
    pub(crate) fn same_structure(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
            && self.structural_generation == other.structural_generation
    }

    pub(crate) fn is_next_structure_of(&self, previous: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &previous.identity)
            && self.structural_generation == previous.structural_generation.wrapping_add(1)
    }
}

impl PartialEq for SequenceStamp {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.identity, &other.identity)
            && self.structural_generation == other.structural_generation
            && self.generation == other.generation
    }
}

impl Eq for SequenceStamp {}

// Resident transcripts and session inputs share individual row values.
// Every mutable access detaches that row. Runtime handles retain their
// existing sharing; this does not freeze their interior state.
// No mutable Vec or slice escapes this boundary.
#[derive(Debug)]
pub(super) struct SharedSequence<E> {
    bodies: Vec<Arc<E>>,
    identity: Arc<()>,
    // Bounded ancestor `(identity, structural_generation, generation)` lineage
    // preserved across non-structural clones so `dirty_indices_since_including_clone`
    // and `rebind_stamp_identity` keep incremental byte accounting intact across
    // repeated copy-on-write `SessionRecord` clones without relaxing
    // `SequenceStamp` equality or `dirty_indices_since`.
    clone_lineage: VecDeque<(Arc<()>, u64, u64)>,
    structural_generation: u64,
    generation: u64,
    dirty_log: VecDeque<(u64, usize)>,
    dirty_log_floor: u64,
}

impl<E> Clone for SharedSequence<E> {
    fn clone(&self) -> Self {
        let mut clone_lineage: VecDeque<(Arc<()>, u64, u64)> = self
            .clone_lineage
            .iter()
            .filter(|(_, sg, _)| *sg == self.structural_generation)
            .cloned()
            .collect();
        if clone_lineage.len() >= SHARED_SEQUENCE_DIRTY_LOG_LIMIT {
            clone_lineage.pop_front();
        }
        clone_lineage.push_back((
            Arc::clone(&self.identity),
            self.structural_generation,
            self.generation,
        ));
        Self {
            bodies: self.bodies.clone(),
            identity: Arc::new(()),
            clone_lineage,
            structural_generation: self.structural_generation,
            generation: self.generation,
            dirty_log: self.dirty_log.clone(),
            dirty_log_floor: self.dirty_log_floor,
        }
    }
}

type SharedIter<'a, E> = std::iter::Map<std::slice::Iter<'a, Arc<E>>, fn(&Arc<E>) -> &E>;

#[cfg(test)]
thread_local! {
    static SHARED_BODY_CLONES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn into_value<E: Clone + 'static>(body: Arc<E>) -> E {
    // Keep the existing transcript-copy observer specific to messages.
    #[cfg(test)]
    if std::any::TypeId::of::<E>() == std::any::TypeId::of::<Message>()
        && Arc::strong_count(&body) > 1
    {
        SHARED_BODY_CLONES.with(|counter| {
            if let Some(count) = counter.get() {
                counter.set(Some(count + 1));
            }
        });
    }
    Arc::unwrap_or_clone(body)
}

impl<E> Default for SharedSequence<E> {
    fn default() -> Self {
        Self {
            bodies: Vec::new(),
            identity: Arc::new(()),
            clone_lineage: VecDeque::new(),
            structural_generation: 0,
            generation: 0,
            dirty_log: VecDeque::new(),
            dirty_log_floor: 0,
        }
    }
}

fn record_dirty_index(
    generation: &mut u64,
    dirty_log: &mut VecDeque<(u64, usize)>,
    dirty_log_floor: &mut u64,
    index: usize,
) {
    *generation = generation
        .checked_add(1)
        .expect("shared sequence mutation generation exhausted");
    // Coalesce repeated in-place edits to the same index into one entry ordered
    // by latest generation so streaming bursts on active sessions never evict
    // the dirty log; only distinct dirty indices beyond the cap advance the floor.
    if let Some(pos) = dirty_log
        .iter()
        .position(|&(_, existing)| existing == index)
    {
        dirty_log.remove(pos);
    } else if dirty_log.len() >= SHARED_SEQUENCE_DIRTY_LOG_LIMIT {
        if let Some((evicted_gen, _)) = dirty_log.pop_front() {
            *dirty_log_floor = (*dirty_log_floor).max(evicted_gen);
        }
    }
    dirty_log.push_back((*generation, index));
}

impl<E: Clone + 'static> SharedSequence<E> {
    pub(crate) fn stamp(&self) -> SequenceStamp {
        SequenceStamp {
            identity: Arc::clone(&self.identity),
            structural_generation: self.structural_generation,
            generation: self.generation,
        }
    }
    /// Returns:
    /// - `Ok(None)` when the sequence has not changed since `since`;
    /// - `Ok(Some(indices))` when only in-place element mutations occurred
    ///   since `since` and all of them fit inside the bounded dirty log;
    /// - `Err(())` when identity changed, a structural change occurred, or the
    ///   dirty log overflowed past `since`.
    pub(crate) fn dirty_indices_since(
        &self,
        since: &SequenceStamp,
    ) -> Result<Option<Vec<usize>>, ()> {
        if !Arc::ptr_eq(&self.identity, &since.identity)
            || self.structural_generation != since.structural_generation
        {
            return Err(());
        }
        if self.generation == since.generation {
            return Ok(None);
        }
        if since.generation < self.dirty_log_floor || since.generation > self.generation {
            return Err(());
        }
        let mut indices = Vec::new();
        for &(entry_gen, idx) in &self.dirty_log {
            if entry_gen > since.generation && !indices.contains(&idx) {
                indices.push(idx);
            }
        }
        Ok(Some(indices))
    }
    fn is_ancestor_stamp(&self, since: &SequenceStamp) -> bool {
        if self.structural_generation != since.structural_generation {
            return false;
        }
        if Arc::ptr_eq(&self.identity, &since.identity) {
            return true;
        }
        self.clone_lineage
            .iter()
            .rev()
            .any(|(ancestor_id, ancestor_sg, ancestor_gen)| {
                Arc::ptr_eq(ancestor_id, &since.identity)
                    && *ancestor_sg == self.structural_generation
                    && since.generation <= *ancestor_gen
            })
    }

    /// Rebinds `stamp.identity` to `self.identity` in O(1) when `stamp` comes
    /// from an exact non-structural ancestor in `clone_lineage`, preserving
    /// `stamp.generation` and any pending pre-clone dirtiness across unbounded
    /// sequences of copy-on-write row detaches.
    pub(crate) fn rebind_stamp_identity(&self, stamp: &mut SequenceStamp) {
        if !Arc::ptr_eq(&self.identity, &stamp.identity) && self.is_ancestor_stamp(stamp) {
            stamp.identity = Arc::clone(&self.identity);
        }
    }

    /// Like [`Self::dirty_indices_since`], but also accepts a stamp from an
    /// exact non-structural ancestor sequence this sequence was cloned from
    /// (at or before the clone generation, with no intervening structural
    /// mutation). Used by `ResidentMessageBytes` so copy-on-write row clones
    /// under immutable SSE snapshots keep incremental accounting and any
    /// pending pre-clone dirtiness without rebuilding every unchanged payload.
    pub(crate) fn dirty_indices_since_including_clone(
        &self,
        since: &SequenceStamp,
    ) -> Result<Option<Vec<usize>>, ()> {
        if !self.is_ancestor_stamp(since) {
            return Err(());
        }
        if self.generation == since.generation {
            return Ok(None);
        }
        if since.generation < self.dirty_log_floor || since.generation > self.generation {
            return Err(());
        }
        let mut indices = Vec::new();
        for &(entry_gen, idx) in &self.dirty_log {
            if entry_gen > since.generation && !indices.contains(&idx) {
                indices.push(idx);
            }
        }
        Ok(Some(indices))
    }
    fn note_structural_mutation(&mut self) {
        self.clone_lineage.clear();
        self.structural_generation = self
            .structural_generation
            .checked_add(1)
            .expect("shared sequence structural generation exhausted");
        self.generation = self
            .generation
            .checked_add(1)
            .expect("shared sequence mutation generation exhausted");
        self.dirty_log.clear();
        self.dirty_log_floor = self.generation;
    }
    pub(super) fn len(&self) -> usize {
        self.bodies.len()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.bodies.is_empty()
    }
    pub(super) fn iter(&self) -> SharedIter<'_, E> {
        self.bodies.iter().map(Arc::as_ref)
    }
    pub(super) fn matching_mut(
        &mut self,
        mut predicate: impl FnMut(&E) -> bool,
    ) -> impl DoubleEndedIterator<Item = (usize, &mut E)> {
        let Self {
            bodies,
            generation,
            dirty_log,
            dirty_log_floor,
            ..
        } = self;
        bodies
            .iter_mut()
            .enumerate()
            .filter(move |(_, body)| predicate(body))
            .map(move |(index, body)| {
                record_dirty_index(generation, dirty_log, dirty_log_floor, index);
                (index, Arc::make_mut(body))
            })
    }
    /// `matching_mut` whose predicate also sees the row index. Rows it
    /// rejects are never detached from another holder of the same row.
    #[cfg(test)]
    pub(super) fn matching_indexed_mut(
        &mut self,
        mut predicate: impl FnMut(usize, &E) -> bool,
    ) -> impl DoubleEndedIterator<Item = (usize, &mut E)> {
        let Self {
            bodies,
            generation,
            dirty_log,
            dirty_log_floor,
            ..
        } = self;
        bodies
            .iter_mut()
            .enumerate()
            .filter(move |(index, body)| predicate(*index, body))
            .map(move |(index, body)| {
                record_dirty_index(generation, dirty_log, dirty_log_floor, index);
                (index, Arc::make_mut(body))
            })
    }
    #[cfg(test)]
    pub(super) fn iter_mut(
        &mut self,
    ) -> impl DoubleEndedIterator<Item = &mut E> + ExactSizeIterator {
        self.note_structural_mutation();
        self.bodies.iter_mut().map(Arc::make_mut)
    }
    #[cfg(test)]
    pub(super) fn last_mut(&mut self) -> Option<&mut E> {
        let index = self.bodies.len().checked_sub(1)?;
        record_dirty_index(
            &mut self.generation,
            &mut self.dirty_log,
            &mut self.dirty_log_floor,
            index,
        );
        self.bodies.last_mut().map(Arc::make_mut)
    }
    pub(super) fn get(&self, index: usize) -> Option<&E> {
        self.bodies.get(index).map(Arc::as_ref)
    }
    pub(super) fn get_mut(&mut self, index: usize) -> Option<&mut E> {
        if index >= self.bodies.len() {
            return None;
        }
        record_dirty_index(
            &mut self.generation,
            &mut self.dirty_log,
            &mut self.dirty_log_floor,
            index,
        );
        self.bodies.get_mut(index).map(Arc::make_mut)
    }
    pub(super) fn first(&self) -> Option<&E> {
        self.get(0)
    }
    pub(super) fn last(&self) -> Option<&E> {
        self.bodies.last().map(Arc::as_ref)
    }
    pub(super) fn push(&mut self, message: E) {
        self.note_structural_mutation();
        self.bodies.push(Arc::new(message));
    }
    pub(super) fn insert(&mut self, index: usize, message: E) {
        self.note_structural_mutation();
        self.bodies.insert(index, Arc::new(message));
    }
    pub(super) fn remove(&mut self, index: usize) -> E {
        self.note_structural_mutation();
        into_value(self.bodies.remove(index))
    }
    #[cfg(test)]
    pub(super) fn observe_shared_body_clones<T>(operation: impl FnOnce() -> T) -> (T, usize) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                SHARED_BODY_CLONES.with(|counter| counter.set(None));
            }
        }
        assert!(
            SHARED_BODY_CLONES
                .with(|counter| counter.replace(Some(0)))
                .is_none()
        );
        let _reset = Reset;
        let result = operation();
        let count = SHARED_BODY_CLONES.with(|counter| counter.get().unwrap());
        (result, count)
    }
    pub(super) fn retain(&mut self, mut predicate: impl FnMut(&E) -> bool) {
        let before = self.bodies.len();
        self.bodies.retain(|body| predicate(body));
        if self.bodies.len() != before {
            self.note_structural_mutation();
        }
    }
    #[cfg(test)]
    pub(super) fn shares_body(&self, index: usize, other: &Self, other_index: usize) -> bool {
        self.bodies
            .get(index)
            .zip(other.bodies.get(other_index))
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
    }
    pub(super) fn identities(&self) -> Vec<std::sync::Weak<E>> {
        self.bodies.iter().map(Arc::downgrade).collect()
    }
    // Weak pins the old allocation against address reuse without owning
    // its body. make_mut dissociates old weak identities before mutation.
    pub(super) fn matches_identity(&self, index: usize, saved: &std::sync::Weak<E>) -> bool {
        self.bodies
            .get(index)
            .is_some_and(|body| std::ptr::eq(saved.as_ptr(), Arc::as_ptr(body)))
    }
    pub(super) fn clear(&mut self) {
        if !self.bodies.is_empty() {
            self.note_structural_mutation();
            self.bodies.clear();
        }
    }
    pub(super) fn truncate(&mut self, len: usize) {
        if len < self.bodies.len() {
            self.note_structural_mutation();
            self.bodies.truncate(len);
        }
    }
    #[cfg(test)]
    pub(super) fn swap(&mut self, a: usize, b: usize) {
        if a != b {
            self.note_structural_mutation();
        }
        self.bodies.swap(a, b);
    }
    #[cfg(test)]
    pub(super) fn reverse(&mut self) {
        if self.bodies.len() > 1 {
            self.note_structural_mutation();
        }
        self.bodies.reverse();
    }
    pub(super) fn window(&self, range: impl std::ops::RangeBounds<usize>) -> Self {
        use std::ops::Bound;
        let start = match range.start_bound() {
            Bound::Included(n) => *n,
            Bound::Excluded(n) => n + 1,
            Bound::Unbounded => 0,
        };
        let end = match range.end_bound() {
            Bound::Included(n) => n + 1,
            Bound::Excluded(n) => *n,
            Bound::Unbounded => self.len(),
        };
        Self {
            bodies: self.bodies[start..end].to_vec(),
            identity: Arc::new(()),
            clone_lineage: VecDeque::new(),
            structural_generation: 0,
            generation: 0,
            dirty_log: VecDeque::new(),
            dirty_log_floor: 0,
        }
    }
}
impl<E: Clone + 'static> From<Vec<E>> for SharedSequence<E> {
    fn from(messages: Vec<E>) -> Self {
        messages.into_iter().collect()
    }
}
impl<E: Clone + 'static> FromIterator<E> for SharedSequence<E> {
    fn from_iter<T: IntoIterator<Item = E>>(messages: T) -> Self {
        Self {
            bodies: messages.into_iter().map(Arc::new).collect(),
            identity: Arc::new(()),
            clone_lineage: VecDeque::new(),
            structural_generation: 0,
            generation: 0,
            dirty_log: VecDeque::new(),
            dirty_log_floor: 0,
        }
    }
}
impl<E: Clone + 'static> Extend<E> for SharedSequence<E> {
    fn extend<T: IntoIterator<Item = E>>(&mut self, messages: T) {
        let before = self.bodies.len();
        self.bodies.extend(messages.into_iter().map(Arc::new));
        if self.bodies.len() != before {
            self.note_structural_mutation();
        }
    }
}
impl<E> std::ops::Index<usize> for SharedSequence<E> {
    type Output = E;
    fn index(&self, index: usize) -> &E {
        &self.bodies[index]
    }
}
impl<E: Clone> std::ops::IndexMut<usize> for SharedSequence<E> {
    fn index_mut(&mut self, index: usize) -> &mut E {
        record_dirty_index(
            &mut self.generation,
            &mut self.dirty_log,
            &mut self.dirty_log_floor,
            index,
        );
        Arc::make_mut(&mut self.bodies[index])
    }
}
impl<'a, E: Clone + 'static> IntoIterator for &'a SharedSequence<E> {
    type Item = &'a E;
    type IntoIter = SharedIter<'a, E>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<'a, E: Clone + 'static> IntoIterator for &'a mut SharedSequence<E> {
    type Item = &'a mut E;
    type IntoIter = std::iter::Map<std::slice::IterMut<'a, Arc<E>>, fn(&mut Arc<E>) -> &mut E>;
    fn into_iter(self) -> Self::IntoIter {
        self.note_structural_mutation();
        self.bodies.iter_mut().map(Arc::make_mut)
    }
}
impl<E: Clone + 'static> IntoIterator for SharedSequence<E> {
    type Item = E;
    type IntoIter = std::iter::Map<std::vec::IntoIter<Arc<E>>, fn(Arc<E>) -> E>;
    fn into_iter(self) -> Self::IntoIter {
        self.bodies.into_iter().map(into_value)
    }
}
impl<E: Clone + Serialize + 'static> Serialize for SharedSequence<E> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}
impl<'de, E: Clone + Deserialize<'de> + 'static> Deserialize<'de> for SharedSequence<E> {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        Vec::<E>::deserialize(deserializer).map(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::{SHARED_SEQUENCE_DIRTY_LOG_LIMIT, SharedSequence};

    #[test]
    fn dirty_log_coalesces_repeated_edits_and_overflows_on_distinct_limit_plus_one() {
        let count = SHARED_SEQUENCE_DIRTY_LOG_LIMIT + 1;
        let mut seq: SharedSequence<usize> = (0..count).collect();
        let start = seq.stamp();

        // Repeated edits to a single index coalesce and never overflow the log.
        for step in 0..(SHARED_SEQUENCE_DIRTY_LOG_LIMIT + 2) {
            seq[0] = step;
        }
        assert_eq!(seq.dirty_indices_since(&start), Ok(Some(vec![0])));

        // Touching all `SHARED_SEQUENCE_DIRTY_LOG_LIMIT` distinct indices fits.
        let before_limit = seq.stamp();
        for idx in 0..SHARED_SEQUENCE_DIRTY_LOG_LIMIT {
            seq[idx] += 1;
        }
        let dirty = seq
            .dirty_indices_since(&before_limit)
            .expect("exact cap must stay in dirty log")
            .expect("edits recorded");
        assert_eq!(dirty.len(), SHARED_SEQUENCE_DIRTY_LOG_LIMIT);

        // One more distinct index evicts the oldest entry and overflows `before_limit`.
        seq[SHARED_SEQUENCE_DIRTY_LOG_LIMIT] += 1;
        assert_eq!(seq.dirty_indices_since(&before_limit), Err(()));
    }
}
