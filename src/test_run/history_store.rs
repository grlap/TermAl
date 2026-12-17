// Maintained candidate indexes for the retained test-run history maps.
// Owns the private store wrappers for test_run_observations, test_run_compacted
// and test_run_registrations: immutable Deref to the underlying BTreeMap, every
// mutation through a helper that keeps the derived indexes equal to the rows,
// and the persistence stamp of the wrapped PersistTracked map. Index membership
// is only a candidate filter: callers re-apply their original predicates, and
// buckets yield candidates in the maps' own key order. Does not own matching
// predicates, persistence, publication or compaction policy. New file, not split
// from another.
use crate::engram::host_adapter::EngramAuthorityStoreKey;
use crate::engram::verification_record::engram_verification_record_tick_eligible;
use crate::persist::{
    PersistCollectionUpdateCounters, PersistMapUpdateOutcome, PersistMetadataStamp, PersistTracked,
};
use crate::test_run::TestRunState;
use crate::test_run::causal_completion::{TestRunCausalKey, test_run_causal_key};
use crate::test_run::compaction::TestRunCompacted;
use crate::test_run::evidence::TestRunEvidenceAssociation;
use crate::test_run::observations::TestRunCommandObservation;
use crate::test_run::registration::TestRunRegistration;
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bounded per-store dirty-key ring buffer so steady-state incremental cuts and
/// fast-commit checks inspect only touched keys in O(dirty) and fall back cleanly
/// to a full scan if more than `DIRTY_KEY_LOG_CAPACITY` mutations occur between
/// observations or if the owning store is replaced.
const DIRTY_KEY_LOG_CAPACITY: usize = 64;

static NEXT_DIRTY_KEY_LOG_ID: AtomicU64 = AtomicU64::new(1);

fn next_dirty_key_log_id() -> u64 {
    NEXT_DIRTY_KEY_LOG_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DirtyKeyEpoch {
    pub(crate) log_id: u64,
    pub(crate) epoch: u64,
    pub(crate) overflow_epoch: u64,
}

#[derive(Debug)]
pub(crate) struct DirtyKeyLog {
    log_id: u64,
    epoch: u64,
    overflow_epoch: u64,
    entries: VecDeque<(u64, String)>,
}

impl Default for DirtyKeyLog {
    fn default() -> Self {
        Self {
            log_id: next_dirty_key_log_id(),
            epoch: 0,
            overflow_epoch: 0,
            entries: VecDeque::new(),
        }
    }
}

impl Clone for DirtyKeyLog {
    fn clone(&self) -> Self {
        Self {
            log_id: next_dirty_key_log_id(),
            epoch: self.epoch,
            overflow_epoch: self.overflow_epoch,
            entries: self.entries.clone(),
        }
    }
}

impl DirtyKeyLog {
    pub(crate) fn record(&mut self, key: &str) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.entries.len() >= DIRTY_KEY_LOG_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back((self.epoch, key.to_owned()));
    }

    pub(crate) fn mark_overflow(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.overflow_epoch = self.overflow_epoch.wrapping_add(1);
        self.entries.clear();
    }

    pub(crate) fn epoch(&self) -> DirtyKeyEpoch {
        DirtyKeyEpoch {
            log_id: self.log_id,
            epoch: self.epoch,
            overflow_epoch: self.overflow_epoch,
        }
    }

    /// Returns:
    /// - `Ok(None)` when zero mutations occurred since `since`,
    /// - `Ok(Some(keys))` with the deduplicated touched keys when all mutations
    ///   since `since` remain in the bounded ring,
    /// - `Err(())` when the store was replaced, an overflow/clear occurred, or
    ///   mutations wrapped off the front of the ring.
    pub(crate) fn keys_since(&self, since: DirtyKeyEpoch) -> Result<Option<Vec<String>>, ()> {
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
        if oldest_epoch > since.epoch.wrapping_add(1) {
            return Err(());
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (entry_epoch, key) in &self.entries {
            if entry_epoch.wrapping_sub(since.epoch) > 0
                && entry_epoch.wrapping_sub(since.epoch) <= delta
                && seen.insert(key.as_str())
            {
                out.push(key.clone());
            }
        }
        Ok(Some(out))
    }
}

/// A `PersistTracked<HashSet<String>>` wrapper that records mutated keys in a
/// bounded `DirtyKeyLog`, allowing steady-state scans and history cuts to
/// ignore mutations on non-indexed runs in O(dirty) without full scans.
#[derive(Debug, Default)]
pub(crate) struct TrackedStringSet {
    inner: PersistTracked<HashSet<String>>,
    dirty: DirtyKeyLog,
}

impl Clone for TrackedStringSet {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.snapshot_clone(),
            dirty: self.dirty.clone(),
        }
    }
}

impl TrackedStringSet {
    pub(crate) fn stamp(&self) -> PersistMetadataStamp {
        self.inner.stamp()
    }

    pub(crate) fn dirty_epoch(&self) -> DirtyKeyEpoch {
        self.dirty.epoch()
    }

    pub(crate) fn dirty_keys_since(&self, since: DirtyKeyEpoch) -> Result<Option<Vec<String>>, ()> {
        self.dirty.keys_since(since)
    }

    pub(crate) fn insert(&mut self, value: String) -> bool {
        self.dirty.record(&value);
        self.inner.insert(value)
    }

    pub(crate) fn remove(&mut self, value: &str) -> bool {
        self.dirty.record(value);
        self.inner.remove(value)
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.dirty.mark_overflow();
        self.inner.clear();
    }
}

impl Deref for TrackedStringSet {
    type Target = HashSet<String>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl From<HashSet<String>> for TrackedStringSet {
    fn from(values: HashSet<String>) -> Self {
        Self {
            inner: values.into(),
            dirty: DirtyKeyLog::default(),
        }
    }
}

impl FromIterator<String> for TrackedStringSet {
    fn from_iter<T: IntoIterator<Item = String>>(iter: T) -> Self {
        Self::from(iter.into_iter().collect::<HashSet<String>>())
    }
}

// Test-only count of index maintenance operations (one per row whose
// memberships are removed or added), for zero-maintenance witnesses.
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_HISTORY_INDEX_MAINTENANCE: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    // Off by default: every test enforces the update_unindexed_fields
    // contract unless a timing witness holds SkipContractGuardForTiming.
    static TEST_SKIP_CONTRACT_GUARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only scope for timing witnesses: skips the update_unindexed_fields
/// contract guard so a timing measures the production path, and restores
/// the previous setting on drop, including during a panic.
#[cfg(test)]
pub(crate) struct SkipContractGuardForTiming {
    previous: bool,
}

#[cfg(test)]
impl SkipContractGuardForTiming {
    pub(crate) fn new() -> Self {
        Self {
            previous: TEST_SKIP_CONTRACT_GUARD.with(|skip| skip.replace(true)),
        }
    }
}

#[cfg(test)]
impl Drop for SkipContractGuardForTiming {
    fn drop(&mut self) {
        TEST_SKIP_CONTRACT_GUARD.with(|skip| skip.set(self.previous));
    }
}

#[cfg(test)]
pub(crate) fn contract_guard_skipped() -> bool {
    TEST_SKIP_CONTRACT_GUARD.with(std::cell::Cell::get)
}

fn count_maintenance() {
    #[cfg(test)]
    TEST_HISTORY_INDEX_MAINTENANCE.with(|count| count.set(count.get() + 1));
}

/// Keeps an index equal to the rows it was built from.
pub(crate) trait RowIndex<V>: Default {
    fn add(&mut self, key: &str, row: &V);
    fn remove(&mut self, key: &str, row: &V);
    /// Optional secondary key recorded in `IndexedRows::dirty_hints` (e.g., an
    /// observation's associated artifact `run_id`, absent for host-observed-only
    /// rows so unrelated host commands do not invalidate artifact scans).
    fn dirty_hint(_row: &V) -> Option<&str> {
        None
    }
}

/// A key's membership in one bucket of a derived index.
fn add_member<K: Ord>(map: &mut BTreeMap<K, BTreeSet<String>>, bucket: K, key: &str) {
    map.entry(bucket).or_default().insert(key.to_owned());
}

fn remove_member<K: Ord + ?Sized, Q: Ord>(
    map: &mut BTreeMap<Q, BTreeSet<String>>,
    bucket: &K,
    key: &str,
) where
    Q: std::borrow::Borrow<K>,
{
    if let Some(members) = map.get_mut(bucket) {
        members.remove(key);
        if members.is_empty() {
            map.remove(bucket);
        }
    }
}

/// Candidates of one bucket, in map key order.
fn members<'a, K: Ord + ?Sized, Q: Ord>(
    map: &'a BTreeMap<Q, BTreeSet<String>>,
    bucket: &K,
) -> impl Iterator<Item = &'a String> + 'a
where
    Q: std::borrow::Borrow<K>,
{
    map.get(bucket).into_iter().flatten()
}

/// A history map whose derived index always equals its rows. The rows are
/// private: there is no DerefMut and no mutable iterator, so every mutation
/// goes through a helper that maintains the index.
pub(crate) struct IndexedRows<V, I> {
    rows: PersistTracked<BTreeMap<String, V>>,
    index: I,
    dirty_keys: DirtyKeyLog,
    dirty_hints: DirtyKeyLog,
    update_counters: Option<Arc<PersistCollectionUpdateCounters>>,
}

impl<V, I: RowIndex<V>> IndexedRows<V, I> {
    fn build(rows: PersistTracked<BTreeMap<String, V>>) -> Self {
        let mut index = I::default();
        for (key, row) in rows.iter() {
            index.add(key, row);
        }
        Self {
            rows,
            index,
            dirty_keys: DirtyKeyLog::default(),
            dirty_hints: DirtyKeyLog::default(),
            update_counters: None,
        }
    }

    pub(crate) fn attach_update_counters(
        &mut self,
        counters: Arc<PersistCollectionUpdateCounters>,
    ) {
        self.update_counters = Some(counters);
    }

    fn record_dirty_hint_change(
        dirty_hints: &mut DirtyKeyLog,
        previous: Option<&V>,
        updated: Option<&V>,
    ) {
        let old_hint = previous.and_then(I::dirty_hint);
        let new_hint = updated.and_then(I::dirty_hint);
        if let Some(hint) = old_hint {
            dirty_hints.record(hint);
        }
        if let Some(hint) = new_hint.filter(|hint| Some(*hint) != old_hint) {
            dirty_hints.record(hint);
        }
    }

    pub(crate) fn index(&self) -> &I {
        &self.index
    }

    pub(crate) fn stamp(&self) -> PersistMetadataStamp {
        self.rows.stamp()
    }

    pub(crate) fn dirty_epoch(&self) -> DirtyKeyEpoch {
        self.dirty_keys.epoch()
    }

    pub(crate) fn dirty_keys_since(&self, since: DirtyKeyEpoch) -> Result<Option<Vec<String>>, ()> {
        self.dirty_keys.keys_since(since)
    }

    pub(crate) fn dirty_hints_epoch(&self) -> DirtyKeyEpoch {
        self.dirty_hints.epoch()
    }

    pub(crate) fn dirty_hints_since(
        &self,
        since: DirtyKeyEpoch,
    ) -> Result<Option<Vec<String>>, ()> {
        self.dirty_hints.keys_since(since)
    }

    /// Takes a mutable borrow of the rows, which stamps them for capture
    /// exactly as a direct mutable borrow of the PersistTracked map did, and
    /// marks the dirty-key log overflowed so any unkeyed mutation falls back
    /// to a full collection capture.
    #[cfg(test)]
    fn rows_mut(&mut self) -> &mut BTreeMap<String, V> {
        self.dirty_keys.mark_overflow();
        &mut self.rows
    }

    pub(crate) fn insert(&mut self, key: String, row: V) -> Option<V>
    where
        V: PartialEq,
    {
        let index = &mut self.index;
        let dirty_keys = &mut self.dirty_keys;
        let dirty_hints = &mut self.dirty_hints;
        let (_, previous) = self
            .rows
            .insert_if_changed(key, row, |key, previous, next| {
                count_maintenance();
                dirty_keys.record(key);
                Self::record_dirty_hint_change(dirty_hints, previous, Some(next));
                if let Some(previous) = previous {
                    index.remove(key, previous);
                }
                index.add(key, next);
            });
        previous
    }

    pub(crate) fn remove(&mut self, key: &str) -> Option<V> {
        let removed = self.rows.remove_if_present(key)?;
        count_maintenance();
        self.dirty_keys.record(key);
        Self::record_dirty_hint_change(&mut self.dirty_hints, Some(&removed), None);
        self.index.remove(key, &removed);
        Some(removed)
    }

    /// Mutates one row on a private candidate copy and installs the row,
    /// index memberships, dirty-key logs, and a single persistence stamp only
    /// when the row actually changes. Unwinding leaves store, index, dirty
    /// logs, and stamp untouched.
    pub(crate) fn update<R>(&mut self, key: &str, change: impl FnOnce(&mut V) -> R) -> Option<R>
    where
        V: Clone + PartialEq,
    {
        match self.rows.update_if_changed(key, change) {
            PersistMapUpdateOutcome::Missing => {
                if let Some(counters) = &self.update_counters {
                    counters.record_missing();
                }
                None
            }
            PersistMapUpdateOutcome::Unchanged(result) => {
                if let Some(counters) = &self.update_counters {
                    counters.record_unchanged();
                }
                Some(result)
            }
            PersistMapUpdateOutcome::Changed { previous, result } => {
                let updated = self.rows.get(key).expect("updated row present");
                count_maintenance();
                self.dirty_keys.record(key);
                Self::record_dirty_hint_change(
                    &mut self.dirty_hints,
                    Some(&previous),
                    Some(updated),
                );
                self.index.remove(key, &previous);
                self.index.add(key, updated);
                if let Some(counters) = &self.update_counters {
                    counters.record_changed();
                }
                Some(result)
            }
        }
    }

    /// Mutates one row on a private candidate copy WITHOUT index maintenance.
    /// Contract: the closure must not change any indexed field. Those are, for
    /// observations: each evidence association's store, binding root execution,
    /// work, run and claim ids and producer observation id (and the evidence
    /// list's membership); summary owner session, run id, terminal state,
    /// ended_at presence, and project_id; monitoring eligibility (report
    /// awaited or launch unconfirmed); grant, runtime, and tool identities;
    /// artifact presence and artifact run id; and whether the observation has
    /// ended. For compacted proofs: summary run id, and each nested
    /// observation's execution id, runtime and tool identities, artifact run
    /// id, and association store and binding ids. For registrations: run id,
    /// original causal request key, causal-binding execution id, pending plain
    /// writer key, whether
    /// native terminal retention is still pending, and whether verification
    /// record ticking still applies (binding fields and non-terminal
    /// verification_record ack). For compacted proofs, also the causal key and
    /// causal-binding execution id from the retained registration. Only
    /// result-filling paths use it (lifecycle read, verification record,
    /// checkpoint, confirmed cursor). Test builds rebuild the row's memberships
    /// before and after and panic before installing on any difference.
    pub(crate) fn update_unindexed_fields<R>(
        &mut self,
        key: &str,
        change: impl FnOnce(&mut V) -> R,
    ) -> Option<R>
    where
        I: PartialEq + std::fmt::Debug,
        V: Clone + PartialEq,
    {
        #[cfg(test)]
        let before_memberships = (!contract_guard_skipped())
            .then(|| {
                self.rows.get(key).map(|row| {
                    let mut memberships = I::default();
                    memberships.add(key, row);
                    memberships
                })
            })
            .flatten();
        let outcome = self.rows.update_if_changed(key, |candidate| {
            let result = change(candidate);
            #[cfg(test)]
            if let Some(before) = before_memberships {
                let mut after = I::default();
                after.add(key, candidate);
                assert_eq!(
                    before, after,
                    "update_unindexed_fields changed an indexed field of {key}"
                );
            }
            result
        });
        match outcome {
            PersistMapUpdateOutcome::Missing => {
                if let Some(counters) = &self.update_counters {
                    counters.record_missing();
                }
                None
            }
            PersistMapUpdateOutcome::Unchanged(result) => {
                if let Some(counters) = &self.update_counters {
                    counters.record_unchanged();
                }
                Some(result)
            }
            PersistMapUpdateOutcome::Changed { previous, result } => {
                let updated = self.rows.get(key).expect("updated row present");
                self.dirty_keys.record(key);
                Self::record_dirty_hint_change(
                    &mut self.dirty_hints,
                    Some(&previous),
                    Some(updated),
                );
                if let Some(counters) = &self.update_counters {
                    counters.record_changed();
                }
                Some(result)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str, &V) -> bool) {
        // Stamp even when nothing is dropped, as the map's own retain did.
        self.rows_mut();
        let dropped: Vec<String> = self
            .rows
            .iter()
            .filter(|(key, row)| !keep(key, row))
            .map(|(key, _)| key.clone())
            .collect();
        for key in dropped {
            self.remove(&key);
        }
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.rows_mut().clear();
        self.index = I::default();
        self.dirty_keys.mark_overflow();
        self.dirty_hints.mark_overflow();
    }

    /// Rebuilds the index from scratch, for test-only consistency oracles.
    #[cfg(test)]
    pub(crate) fn rebuilt_index(&self) -> I {
        let mut index = I::default();
        for (key, row) in self.rows.iter() {
            index.add(key, row);
        }
        index
    }

    /// Test-only mutable access to one row. The guard takes the row out of
    /// the index and puts its current fields back when dropped, so the
    /// index equals the rows again once the guard is gone.
    #[cfg(test)]
    pub(crate) fn get_mut(&mut self, key: &str) -> Option<RowGuard<'_, V, I>> {
        let row = self.rows.get(key)?;
        count_maintenance();
        self.dirty_keys.record(key);
        if let Some(hint) = I::dirty_hint(row) {
            self.dirty_hints.record(hint);
        }
        self.index.remove(key, row);
        Some(RowGuard {
            store: self,
            key: key.to_owned(),
        })
    }

    /// Test-only mutation of every row, each reindexed.
    #[cfg(test)]
    pub(crate) fn for_each_mut(&mut self, mut change: impl FnMut(&mut V))
    where
        V: Clone + PartialEq,
    {
        let keys: Vec<String> = self.rows.keys().cloned().collect();
        for key in keys {
            self.update(&key, &mut change);
        }
    }
}

#[cfg(test)]
pub(crate) struct RowGuard<'a, V, I: RowIndex<V>> {
    store: &'a mut IndexedRows<V, I>,
    key: String,
}

#[cfg(test)]
impl<V, I: RowIndex<V>> Deref for RowGuard<'_, V, I> {
    type Target = V;
    fn deref(&self) -> &V {
        self.store.rows.get(&self.key).expect("guarded row")
    }
}

#[cfg(test)]
impl<V, I: RowIndex<V>> std::ops::DerefMut for RowGuard<'_, V, I> {
    fn deref_mut(&mut self) -> &mut V {
        let rows: &mut BTreeMap<String, V> = &mut self.store.rows;
        rows.get_mut(&self.key).expect("guarded row")
    }
}

#[cfg(test)]
impl<V, I: RowIndex<V>> Drop for RowGuard<'_, V, I> {
    fn drop(&mut self) {
        let store = &mut *self.store;
        if let Some(row) = store.rows.get(&self.key) {
            if let Some(hint) = I::dirty_hint(row) {
                store.dirty_hints.record(hint);
            }
            store.index.add(&self.key, row);
        }
    }
}

impl<V: Clone, I: Clone> Clone for IndexedRows<V, I> {
    fn clone(&self) -> Self {
        Self {
            rows: self.rows.snapshot_clone(),
            index: self.index.clone(),
            dirty_keys: self.dirty_keys.clone(),
            dirty_hints: self.dirty_hints.clone(),
            update_counters: self.update_counters.clone(),
        }
    }
}

impl<V: PartialEq, I> PartialEq for IndexedRows<V, I> {
    fn eq(&self, other: &Self) -> bool {
        *self.rows == *other.rows
    }
}

impl<V: PartialEq, I> PartialEq<BTreeMap<String, V>> for IndexedRows<V, I> {
    fn eq(&self, other: &BTreeMap<String, V>) -> bool {
        *self.rows == *other
    }
}

impl<V, I> Deref for IndexedRows<V, I> {
    type Target = BTreeMap<String, V>;
    fn deref(&self) -> &BTreeMap<String, V> {
        &self.rows
    }
}

impl<V, I: RowIndex<V>> Default for IndexedRows<V, I> {
    fn default() -> Self {
        Self::build(PersistTracked::default())
    }
}

impl<V, I: RowIndex<V>> From<PersistTracked<BTreeMap<String, V>>> for IndexedRows<V, I> {
    fn from(rows: PersistTracked<BTreeMap<String, V>>) -> Self {
        Self::build(rows)
    }
}

impl<V, I: RowIndex<V>> FromIterator<(String, V)> for IndexedRows<V, I> {
    fn from_iter<T: IntoIterator<Item = (String, V)>>(iter: T) -> Self {
        Self::build(iter.into_iter().collect())
    }
}

impl<'a, V, I> IntoIterator for &'a IndexedRows<V, I> {
    type Item = (&'a String, &'a V);
    type IntoIter = std::collections::btree_map::Iter<'a, String, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.rows.iter()
    }
}

/// Test-only consuming iteration over the rows, as the map's own.
#[cfg(test)]
impl<V, I> IntoIterator for IndexedRows<V, I> {
    type Item = (String, V);
    type IntoIter = std::collections::btree_map::IntoIter<String, V>;
    fn into_iter(mut self) -> Self::IntoIter {
        std::mem::take(&mut *self.rows).into_iter()
    }
}

impl<V: std::fmt::Debug, I> std::fmt::Debug for IndexedRows<V, I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.rows.fmt(f)
    }
}

/// The exact lifecycle a revalidation read authorizes: store plus the
/// binding's root execution, work, run and claim.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TestRunLifecycleKey {
    store: EngramAuthorityStoreKey,
    root_execution_id: String,
    work_id: String,
    run_id: String,
    claim_id: String,
}

impl TestRunLifecycleKey {
    pub(crate) fn new(
        store: &EngramAuthorityStoreKey,
        root_execution_id: &str,
        work_id: &str,
        run_id: &str,
        claim_id: &str,
    ) -> Self {
        Self {
            store: store.clone(),
            root_execution_id: root_execution_id.to_owned(),
            work_id: work_id.to_owned(),
            run_id: run_id.to_owned(),
            claim_id: claim_id.to_owned(),
        }
    }

    fn of(association: &TestRunEvidenceAssociation) -> Self {
        Self::new(
            &association.store,
            &association.binding.root_execution_id,
            &association.binding.work_id,
            &association.binding.run_id,
            &association.binding.claim_id,
        )
    }

    pub(crate) fn store(&self) -> &EngramAuthorityStoreKey {
        &self.store
    }

    pub(crate) fn root_execution_id(&self) -> &str {
        &self.root_execution_id
    }

    pub(crate) fn work_id(&self) -> &str {
        &self.work_id
    }

    pub(crate) fn run_id(&self) -> &str {
        &self.run_id
    }

    pub(crate) fn claim_id(&self) -> &str {
        &self.claim_id
    }
}

/// The bucket a reported check's association scan narrows to: owner,
/// grant and tool. Fingerprint, start time and worktree stay predicates.
pub(crate) type TestRunCheckBucket = (Option<String>, Option<String>, String);

fn check_bucket(row: &TestRunCommandObservation) -> TestRunCheckBucket {
    (
        row.summary.owner_session_id.clone(),
        row.grant_identity.clone(),
        row.tool_identity.clone(),
    )
}

/// The bucket a Codex reused-item ownership lookup narrows to: owner,
/// runtime identity, and tool identity.
pub(crate) type TestRunRuntimeToolBucket = (Option<String>, Option<String>, String);

fn runtime_tool_bucket(row: &TestRunCommandObservation) -> TestRunRuntimeToolBucket {
    (
        row.summary.owner_session_id.clone(),
        row.runtime_identity.clone(),
        row.tool_identity.clone(),
    )
}

/// Candidate indexes over live observations, keyed by actual map key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestRunObservationIndex {
    lifecycle: BTreeMap<TestRunLifecycleKey, BTreeSet<String>>,
    producer: BTreeMap<String, BTreeSet<String>>,
    check: BTreeMap<TestRunCheckBucket, BTreeSet<String>>,
    runtime_tool: BTreeMap<TestRunRuntimeToolBucket, BTreeSet<String>>,
    summary_run: BTreeMap<String, BTreeSet<String>>,
    artifact_run: BTreeMap<String, BTreeSet<String>>,
    unfinished_artifact_run: BTreeMap<String, BTreeSet<String>>,
    terminal_by_project: BTreeMap<Option<String>, BTreeSet<String>>,
    terminal_artifact_run: BTreeMap<String, BTreeSet<String>>,
    monitored: BTreeSet<String>,
}

pub(crate) fn observation_is_terminal(row: &TestRunCommandObservation) -> bool {
    matches!(
        row.summary.state,
        TestRunState::Passed | TestRunState::Failed
    ) && row.summary.ended_at.is_some()
}

pub(crate) fn observation_is_monitored(row: &TestRunCommandObservation) -> bool {
    row.awaiting_runtime_report() || row.has_unconfirmed_launch()
}

/// Shared derived-index membership definition for one observation row, consumed
/// identically by the in-memory candidate index and the disk-only SQLite index.
pub(crate) enum TestRunObservationMembership<'a> {
    Lifecycle(TestRunLifecycleKey),
    Producer(&'a str),
    Check(TestRunCheckBucket),
    RuntimeTool(TestRunRuntimeToolBucket),
    SummaryRun(&'a str),
    ArtifactRun(&'a str),
    TerminalByProject(Option<&'a str>),
    TerminalArtifactRun(&'a str),
    UnfinishedArtifactRun(&'a str),
}

pub(crate) fn for_each_observation_index_membership<'a>(
    row: &'a TestRunCommandObservation,
    mut visit: impl FnMut(TestRunObservationMembership<'a>),
) {
    for association in &row.evidence {
        visit(TestRunObservationMembership::Lifecycle(
            TestRunLifecycleKey::of(association),
        ));
        visit(TestRunObservationMembership::Producer(
            association.producer_observation_id.as_str(),
        ));
    }
    visit(TestRunObservationMembership::Check(check_bucket(row)));
    visit(TestRunObservationMembership::RuntimeTool(
        runtime_tool_bucket(row),
    ));
    visit(TestRunObservationMembership::SummaryRun(
        row.summary.run_id.as_str(),
    ));
    let terminal = observation_is_terminal(row);
    if terminal {
        visit(TestRunObservationMembership::TerminalByProject(
            row.summary.project_id.as_deref(),
        ));
    }
    if let Some(artifact) = &row.artifact {
        visit(TestRunObservationMembership::ArtifactRun(
            artifact.run_id.as_str(),
        ));
        if row.summary.ended_at.is_none() {
            visit(TestRunObservationMembership::UnfinishedArtifactRun(
                artifact.run_id.as_str(),
            ));
        }
        if terminal {
            visit(TestRunObservationMembership::TerminalArtifactRun(
                artifact.run_id.as_str(),
            ));
        }
    }
}

impl RowIndex<TestRunCommandObservation> for TestRunObservationIndex {
    fn dirty_hint(row: &TestRunCommandObservation) -> Option<&str> {
        row.artifact
            .as_ref()
            .map(|artifact| artifact.run_id.as_str())
    }

    fn add(&mut self, key: &str, row: &TestRunCommandObservation) {
        for_each_observation_index_membership(row, |membership| match membership {
            TestRunObservationMembership::Lifecycle(lifecycle) => {
                add_member(&mut self.lifecycle, lifecycle, key);
            }
            TestRunObservationMembership::Producer(producer) => {
                add_member(&mut self.producer, producer.to_owned(), key);
            }
            TestRunObservationMembership::Check(bucket) => {
                add_member(&mut self.check, bucket, key);
            }
            TestRunObservationMembership::RuntimeTool(bucket) => {
                add_member(&mut self.runtime_tool, bucket, key);
            }
            TestRunObservationMembership::SummaryRun(run_id) => {
                add_member(&mut self.summary_run, run_id.to_owned(), key);
            }
            TestRunObservationMembership::ArtifactRun(run_id) => {
                add_member(&mut self.artifact_run, run_id.to_owned(), key);
            }
            TestRunObservationMembership::TerminalByProject(project_id) => {
                add_member(
                    &mut self.terminal_by_project,
                    project_id.map(str::to_owned),
                    key,
                );
            }
            TestRunObservationMembership::TerminalArtifactRun(run_id) => {
                add_member(&mut self.terminal_artifact_run, run_id.to_owned(), key);
            }
            TestRunObservationMembership::UnfinishedArtifactRun(run_id) => {
                add_member(&mut self.unfinished_artifact_run, run_id.to_owned(), key);
            }
        });
        if observation_is_monitored(row) {
            self.monitored.insert(key.to_owned());
        }
    }

    fn remove(&mut self, key: &str, row: &TestRunCommandObservation) {
        for_each_observation_index_membership(row, |membership| match membership {
            TestRunObservationMembership::Lifecycle(lifecycle) => {
                remove_member(&mut self.lifecycle, &lifecycle, key);
            }
            TestRunObservationMembership::Producer(producer) => {
                remove_member(&mut self.producer, producer, key);
            }
            TestRunObservationMembership::Check(bucket) => {
                remove_member(&mut self.check, &bucket, key);
            }
            TestRunObservationMembership::RuntimeTool(bucket) => {
                remove_member(&mut self.runtime_tool, &bucket, key);
            }
            TestRunObservationMembership::SummaryRun(run_id) => {
                remove_member(&mut self.summary_run, run_id, key);
            }
            TestRunObservationMembership::ArtifactRun(run_id) => {
                remove_member(&mut self.artifact_run, run_id, key);
            }
            TestRunObservationMembership::TerminalByProject(project_id) => {
                remove_member(
                    &mut self.terminal_by_project,
                    &project_id.map(str::to_owned),
                    key,
                );
            }
            TestRunObservationMembership::TerminalArtifactRun(run_id) => {
                remove_member(&mut self.terminal_artifact_run, run_id, key);
            }
            TestRunObservationMembership::UnfinishedArtifactRun(run_id) => {
                remove_member(&mut self.unfinished_artifact_run, run_id, key);
            }
        });
        self.monitored.remove(key);
    }
}

impl TestRunObservationIndex {
    pub(crate) fn lifecycle(&self, key: &TestRunLifecycleKey) -> impl Iterator<Item = &String> {
        members(&self.lifecycle, key)
    }
    pub(crate) fn producer(&self, observation_id: &str) -> impl Iterator<Item = &String> {
        members(&self.producer, observation_id)
    }
    pub(crate) fn check(&self, bucket: &TestRunCheckBucket) -> impl Iterator<Item = &String> {
        members(&self.check, bucket)
    }
    pub(crate) fn runtime_tool(
        &self,
        bucket: &TestRunRuntimeToolBucket,
    ) -> impl Iterator<Item = &String> {
        members(&self.runtime_tool, bucket)
    }
    pub(crate) fn summary_run(&self, run_id: &str) -> impl Iterator<Item = &String> {
        members(&self.summary_run, run_id)
    }
    pub(crate) fn artifact_run(&self, run_id: &str) -> impl Iterator<Item = &String> {
        members(&self.artifact_run, run_id)
    }
    pub(crate) fn terminal_for_project(
        &self,
        project_id: &Option<String>,
    ) -> impl Iterator<Item = &String> {
        members(&self.terminal_by_project, project_id)
    }
    pub(crate) fn all_terminal_keys(&self) -> impl Iterator<Item = &String> {
        self.terminal_by_project.values().flatten()
    }
    pub(crate) fn terminal_artifact_runs(&self) -> impl Iterator<Item = &String> {
        self.terminal_artifact_run.keys()
    }
    pub(crate) fn has_terminal_artifact_run(&self, run_id: &str) -> bool {
        self.terminal_artifact_run.contains_key(run_id)
    }

    pub(crate) fn unfinished_artifact_runs(&self) -> impl Iterator<Item = &String> {
        self.unfinished_artifact_run.keys()
    }

    pub(crate) fn unfinished_artifact_rows(&self, run_id: &str) -> impl Iterator<Item = &String> {
        members(&self.unfinished_artifact_run, run_id)
    }

    pub(crate) fn monitored_after(&self, after: Option<&str>) -> impl Iterator<Item = &String> {
        use std::ops::Bound::{Excluded, Unbounded};
        self.monitored
            .range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
    }
}

/// Candidate indexes over compacted proofs, keyed by actual map key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestRunCompactedIndex {
    causal: BTreeMap<TestRunCausalKey, BTreeSet<String>>,
    causal_execution: BTreeMap<String, BTreeSet<String>>,
    lifecycle: BTreeMap<TestRunLifecycleKey, BTreeSet<String>>,
    summary_run: BTreeMap<String, BTreeSet<String>>,
    artifact_run: BTreeMap<String, BTreeSet<String>>,
    runtime_tool: BTreeMap<TestRunRuntimeToolBucket, BTreeSet<String>>,
    execution: BTreeMap<String, BTreeSet<String>>,
}

/// Shared derived-index membership definition for one compacted proof row,
/// consumed identically by the in-memory candidate index and the disk-only
/// SQLite index.
pub(crate) enum TestRunCompactedMembership<'a> {
    Causal(TestRunCausalKey),
    CausalExecution(&'a str),
    Lifecycle(TestRunLifecycleKey),
    RuntimeTool(TestRunRuntimeToolBucket),
    ArtifactRun(&'a str),
    Execution(&'a str),
    SummaryRun(&'a str),
}

pub(crate) fn for_each_compacted_index_membership<'a>(
    row: &'a TestRunCompacted,
    mut visit: impl FnMut(TestRunCompactedMembership<'a>),
) {
    if let Some(causal) = row.registration.as_ref().and_then(test_run_causal_key) {
        visit(TestRunCompactedMembership::Causal(causal));
    }
    if let Some(exec_id) = row
        .registration
        .as_ref()
        .and_then(|reg| reg.causal_binding.as_ref())
        .map(|binding| binding.execution_id())
    {
        visit(TestRunCompactedMembership::CausalExecution(exec_id));
    }
    for observation in &row.observations {
        for association in &observation.evidence {
            visit(TestRunCompactedMembership::Lifecycle(
                TestRunLifecycleKey::of(association),
            ));
        }
        visit(TestRunCompactedMembership::RuntimeTool(
            runtime_tool_bucket(observation),
        ));
        if let Some(artifact) = &observation.artifact {
            visit(TestRunCompactedMembership::ArtifactRun(
                artifact.run_id.as_str(),
            ));
        }
        visit(TestRunCompactedMembership::Execution(
            observation.execution_id.as_str(),
        ));
    }
    visit(TestRunCompactedMembership::SummaryRun(
        row.summary.run_id.as_str(),
    ));
}

impl RowIndex<TestRunCompacted> for TestRunCompactedIndex {
    fn add(&mut self, key: &str, row: &TestRunCompacted) {
        for_each_compacted_index_membership(row, |membership| match membership {
            TestRunCompactedMembership::Causal(causal) => {
                add_member(&mut self.causal, causal, key);
            }
            TestRunCompactedMembership::CausalExecution(exec_id) => {
                add_member(&mut self.causal_execution, exec_id.to_owned(), key);
            }
            TestRunCompactedMembership::Lifecycle(lifecycle) => {
                add_member(&mut self.lifecycle, lifecycle, key);
            }
            TestRunCompactedMembership::RuntimeTool(bucket) => {
                add_member(&mut self.runtime_tool, bucket, key);
            }
            TestRunCompactedMembership::ArtifactRun(run_id) => {
                add_member(&mut self.artifact_run, run_id.to_owned(), key);
            }
            TestRunCompactedMembership::Execution(exec_id) => {
                add_member(&mut self.execution, exec_id.to_owned(), key);
            }
            TestRunCompactedMembership::SummaryRun(run_id) => {
                add_member(&mut self.summary_run, run_id.to_owned(), key);
            }
        });
    }

    fn remove(&mut self, key: &str, row: &TestRunCompacted) {
        for_each_compacted_index_membership(row, |membership| match membership {
            TestRunCompactedMembership::Causal(causal) => {
                remove_member(&mut self.causal, &causal, key);
            }
            TestRunCompactedMembership::CausalExecution(exec_id) => {
                remove_member(&mut self.causal_execution, exec_id, key);
            }
            TestRunCompactedMembership::Lifecycle(lifecycle) => {
                remove_member(&mut self.lifecycle, &lifecycle, key);
            }
            TestRunCompactedMembership::RuntimeTool(bucket) => {
                remove_member(&mut self.runtime_tool, &bucket, key);
            }
            TestRunCompactedMembership::ArtifactRun(run_id) => {
                remove_member(&mut self.artifact_run, run_id, key);
            }
            TestRunCompactedMembership::Execution(exec_id) => {
                remove_member(&mut self.execution, exec_id, key);
            }
            TestRunCompactedMembership::SummaryRun(run_id) => {
                remove_member(&mut self.summary_run, run_id, key);
            }
        });
    }
}

impl TestRunCompactedIndex {
    pub(crate) fn causal(&self, key: &TestRunCausalKey) -> impl Iterator<Item = &String> {
        members(&self.causal, key)
    }
    pub(crate) fn causal_execution(&self, execution_id: &str) -> impl Iterator<Item = &String> {
        members(&self.causal_execution, execution_id)
    }
    pub(crate) fn lifecycle(&self, key: &TestRunLifecycleKey) -> impl Iterator<Item = &String> {
        members(&self.lifecycle, key)
    }
    pub(crate) fn summary_run(&self, run_id: &str) -> impl Iterator<Item = &String> {
        members(&self.summary_run, run_id)
    }
    pub(crate) fn artifact_run(&self, run_id: &str) -> impl Iterator<Item = &String> {
        members(&self.artifact_run, run_id)
    }
    pub(crate) fn runtime_tool(
        &self,
        bucket: &TestRunRuntimeToolBucket,
    ) -> impl Iterator<Item = &String> {
        members(&self.runtime_tool, bucket)
    }
    pub(crate) fn execution(&self, execution_id: &str) -> impl Iterator<Item = &String> {
        members(&self.execution, execution_id)
    }
}

/// Registration map keys by the run id each registration carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestRunRegistrationIndex {
    causal: BTreeMap<TestRunCausalKey, BTreeSet<String>>,
    causal_execution: BTreeMap<String, BTreeSet<String>>,
    run: BTreeMap<String, BTreeSet<String>>,
    pending_native_run: BTreeSet<String>,
    plain_writers: BTreeMap<String, BTreeSet<String>>,
    pending_verification_run: BTreeSet<String>,
}

pub(crate) fn registration_needs_native_terminal_retention(row: &TestRunRegistration) -> bool {
    // A run without native origin still needs its first diagnostic. Once
    // diagnosed, it cannot gain original origin from a later observation.
    row.native_completion.is_none()
        && (row.native_origin.is_some() || row.native_completion_refusal.is_none())
}

pub(crate) fn registration_has_pending_plain_writer(row: &TestRunRegistration) -> bool {
    row.pending_plain_writer.root().is_some()
}

/// Shared derived-index membership definition for one registration row,
/// consumed identically by the in-memory candidate index and the disk-only
/// SQLite index.
pub(crate) enum TestRunRegistrationMembership<'a> {
    PlainWriter(&'a str),
    Causal(TestRunCausalKey),
    CausalExecution(&'a str),
    Run(&'a str),
}

pub(crate) fn for_each_registration_index_membership<'a>(
    row: &'a TestRunRegistration,
    mut visit: impl FnMut(TestRunRegistrationMembership<'a>),
) {
    if let Some(root) = row.pending_plain_writer.root() {
        visit(TestRunRegistrationMembership::PlainWriter(root.as_str()));
    }
    if let Some(causal) = test_run_causal_key(row) {
        visit(TestRunRegistrationMembership::Causal(causal));
    }
    if let Some(binding) = &row.causal_binding {
        visit(TestRunRegistrationMembership::CausalExecution(
            binding.execution_id(),
        ));
    }
    visit(TestRunRegistrationMembership::Run(row.run_id.as_str()));
}

impl RowIndex<TestRunRegistration> for TestRunRegistrationIndex {
    fn add(&mut self, key: &str, row: &TestRunRegistration) {
        for_each_registration_index_membership(row, |membership| match membership {
            TestRunRegistrationMembership::PlainWriter(root) => {
                add_member(&mut self.plain_writers, root.to_owned(), key);
            }
            TestRunRegistrationMembership::Causal(causal) => {
                add_member(&mut self.causal, causal, key);
            }
            TestRunRegistrationMembership::CausalExecution(exec_id) => {
                add_member(&mut self.causal_execution, exec_id.to_owned(), key);
            }
            TestRunRegistrationMembership::Run(run_id) => {
                add_member(&mut self.run, run_id.to_owned(), key);
            }
        });
        if registration_needs_native_terminal_retention(row) {
            self.pending_native_run.insert(key.to_owned());
        }
        if engram_verification_record_tick_eligible(row) {
            self.pending_verification_run.insert(key.to_owned());
        }
    }
    fn remove(&mut self, key: &str, row: &TestRunRegistration) {
        for_each_registration_index_membership(row, |membership| match membership {
            TestRunRegistrationMembership::PlainWriter(root) => {
                remove_member(&mut self.plain_writers, root, key);
            }
            TestRunRegistrationMembership::Causal(causal) => {
                remove_member(&mut self.causal, &causal, key);
            }
            TestRunRegistrationMembership::CausalExecution(exec_id) => {
                remove_member(&mut self.causal_execution, exec_id, key);
            }
            TestRunRegistrationMembership::Run(run_id) => {
                remove_member(&mut self.run, run_id, key);
            }
        });
        if registration_needs_native_terminal_retention(row) {
            self.pending_native_run.remove(key);
        }
        if engram_verification_record_tick_eligible(row) {
            self.pending_verification_run.remove(key);
        }
    }
}

impl TestRunRegistrationIndex {
    pub(crate) fn plain_writers(&self, root: &str) -> impl Iterator<Item = &String> {
        members(&self.plain_writers, root)
    }

    pub(crate) fn pending_plain_runs(&self) -> impl Iterator<Item = &String> {
        self.plain_writers.values().flatten()
    }

    pub(crate) fn causal(&self, key: &TestRunCausalKey) -> impl Iterator<Item = &String> {
        members(&self.causal, key)
    }
    pub(crate) fn causal_execution(&self, execution_id: &str) -> impl Iterator<Item = &String> {
        members(&self.causal_execution, execution_id)
    }
    pub(crate) fn run(&self, run_id: &str) -> impl Iterator<Item = &String> {
        members(&self.run, run_id)
    }

    // Retention finds the registration by the artifact run's actual map key.
    pub(crate) fn pending_native_runs(&self) -> impl Iterator<Item = &String> {
        self.pending_native_run.iter()
    }

    pub(crate) fn has_pending_verification_runs(&self) -> bool {
        !self.pending_verification_run.is_empty()
    }

    pub(crate) fn pending_verification_runs(&self) -> impl Iterator<Item = &String> {
        self.pending_verification_run.iter()
    }
}

pub(crate) type TestRunObservationStore =
    IndexedRows<TestRunCommandObservation, TestRunObservationIndex>;
pub(crate) type TestRunCompactedStore = IndexedRows<TestRunCompacted, TestRunCompactedIndex>;
pub(crate) type TestRunRegistrationStore =
    IndexedRows<TestRunRegistration, TestRunRegistrationIndex>;
