// Private-storage ordered observation logs and out-of-record persistence
// tracking for `EngramRuntimeClosingJob` and `EngramRuntimeObservationReport`.
//
// Invariants:
// - Neither collection exposes mutable slice/vector access; every insert,
//   in-place update, removal, eviction, or settlement-order move stamps a
//   globally monotonic process-lifetime version (`AtomicU64`).
// - Sparse `seq` values remain strictly increasing across live entries and
//   are never renumbered on deletion or eviction, preserving FIFO order in
//   SQLite without rewriting surviving rows.
// - Committed state (`SessionObservationPersistState`) lives on `StateInner`
//   keyed by session id and matched against `PersistSessionWriteStamp`
//   incarnation, never inside `SessionRecord`, so whole-record clone-and-
//   restore sites cannot revert generations or silently lose pending deltas.

use crate::engram::unadmitted::capture::EngramRuntimeClosingJob;
use crate::engram::unadmitted::delivery::EngramRuntimeObservationReport;
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::ops::{Deref, Index};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const ENGRAM_OBSERVATION_STORAGE_VERSION: u32 = 1;

static NEXT_ENGRAM_OBSERVATION_VERSION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_engram_observation_version() -> u64 {
    NEXT_ENGRAM_OBSERVATION_VERSION.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ObservationPersistStats {
    pub(crate) history_body_clones: usize,
    pub(crate) history_encodes: usize,
    pub(crate) history_encoded_bytes: usize,
    pub(crate) history_sql_reads: usize,
    pub(crate) history_sql_read_bytes: usize,
    pub(crate) history_sql_upserts: usize,
    pub(crate) history_sql_deletes: usize,
    pub(crate) history_sql_written_bytes: usize,
    pub(crate) history_boot_queries: usize,
    pub(crate) history_full_snapshot_writes: usize,
}

#[cfg(test)]
thread_local! {
    static TEST_OBSERVATION_PERSIST_STATS: std::cell::Cell<ObservationPersistStats> =
        const { std::cell::Cell::new(ObservationPersistStats {
            history_body_clones: 0,
            history_encodes: 0,
            history_encoded_bytes: 0,
            history_sql_reads: 0,
            history_sql_read_bytes: 0,
            history_sql_upserts: 0,
            history_sql_deletes: 0,
            history_sql_written_bytes: 0,
            history_boot_queries: 0,
            history_full_snapshot_writes: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn reset_test_observation_persist_stats() {
    TEST_OBSERVATION_PERSIST_STATS.with(|slot| slot.set(ObservationPersistStats::default()));
}

#[cfg(test)]
pub(crate) fn test_observation_persist_stats() -> ObservationPersistStats {
    TEST_OBSERVATION_PERSIST_STATS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub(crate) fn record_test_observation_persist_stat(
    update: impl FnOnce(&mut ObservationPersistStats),
) {
    TEST_OBSERVATION_PERSIST_STATS.with(|slot| {
        let mut stats = slot.get();
        update(&mut stats);
        slot.set(stats);
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum EngramObservationKind {
    ClosingJob,
    Report,
}

impl EngramObservationKind {
    pub(crate) const fn as_sql_str(self) -> &'static str {
        match self {
            Self::ClosingJob => "closing_job",
            Self::Report => "report",
        }
    }

    pub(crate) fn from_sql_str(raw: &str) -> Option<Self> {
        match raw {
            "closing_job" => Some(Self::ClosingJob),
            "report" => Some(Self::Report),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct EngramObservationKey {
    pub(crate) kind: EngramObservationKind,
    pub(crate) turn_ref: String,
}

impl EngramObservationKey {
    pub(crate) fn closing_job(turn_ref: impl Into<String>) -> Self {
        Self {
            kind: EngramObservationKind::ClosingJob,
            turn_ref: turn_ref.into(),
        }
    }

    pub(crate) fn report(turn_ref: impl Into<String>) -> Self {
        Self {
            kind: EngramObservationKind::Report,
            turn_ref: turn_ref.into(),
        }
    }
}

pub(crate) trait EngramObservationEntry {
    fn turn_ref(&self) -> &str;
}

impl EngramObservationEntry for EngramRuntimeClosingJob {
    fn turn_ref(&self) -> &str {
        &self.trace.host_turn_ref
    }
}

impl EngramObservationEntry for EngramRuntimeObservationReport {
    fn turn_ref(&self) -> &str {
        &self.host_turn_ref
    }
}

/// Ordered observation history log with private storage.
///
/// Exposes only read-only slice/iterator views and tracked mutators so every
/// insert, update, removal, eviction, or settlement-order move advances the
/// monotonic version.
#[derive(Clone, Debug)]
pub(crate) struct EngramObservationLog<T> {
    entries: Vec<T>,
    seqs: Vec<u64>,
    versions: Vec<u64>,
    next_seq: u64,
    log_version: u64,
}

impl<T> Default for EngramObservationLog<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: PartialEq> PartialEq for EngramObservationLog<T> {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl<T: Eq> Eq for EngramObservationLog<T> {}

impl<T: PartialEq> PartialEq<[T]> for EngramObservationLog<T> {
    fn eq(&self, other: &[T]) -> bool {
        self.entries.as_slice() == other
    }
}

impl<T: PartialEq> PartialEq<&[T]> for EngramObservationLog<T> {
    fn eq(&self, other: &&[T]) -> bool {
        self.entries.as_slice() == *other
    }
}

impl<T: PartialEq, const N: usize> PartialEq<[T; N]> for EngramObservationLog<T> {
    fn eq(&self, other: &[T; N]) -> bool {
        self.entries.as_slice() == other.as_slice()
    }
}

impl<T: PartialEq> PartialEq<Vec<T>> for EngramObservationLog<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.entries == *other
    }
}

impl<T: serde::Serialize> serde::Serialize for EngramObservationLog<T> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}

impl<T> From<Vec<T>> for EngramObservationLog<T> {
    fn from(entries: Vec<T>) -> Self {
        Self::from_legacy(entries)
    }
}

impl<T> FromIterator<T> for EngramObservationLog<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self::from_legacy(iter.into_iter().collect())
    }
}

impl<T> Deref for EngramObservationLog<T> {
    type Target = [T];

    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl<T> AsRef<[T]> for EngramObservationLog<T> {
    fn as_ref(&self) -> &[T] {
        &self.entries
    }
}

impl<T> Index<usize> for EngramObservationLog<T> {
    type Output = T;

    fn index(&self, index: usize) -> &Self::Output {
        &self.entries[index]
    }
}

impl<'a, T> IntoIterator for &'a EngramObservationLog<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.entries.iter()
    }
}

impl<T> EngramObservationLog<T> {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
            seqs: Vec::new(),
            versions: Vec::new(),
            next_seq: 0,
            log_version: next_engram_observation_version(),
        }
    }

    /// Constructs a log from rows loaded out of `session_engram_observations`
    /// already sorted by `(seq, turn_ref)`. Validates that every `seq` fits in
    /// SQLite's non-negative `INTEGER` range and computes a checked successor.
    pub(crate) fn from_loaded(rows: Vec<(u64, T)>) -> Result<Self> {
        let mut entries = Vec::with_capacity(rows.len());
        let mut seqs = Vec::with_capacity(rows.len());
        let mut versions = Vec::with_capacity(rows.len());
        let mut max_seq: Option<u64> = None;
        let log_version = next_engram_observation_version();
        for (seq, value) in rows {
            let _ = i64::try_from(seq).map_err(|_| {
                anyhow::anyhow!("persisted observation seq `{seq}` exceeds SQLite integer range")
            })?;
            if let Some(prev) = max_seq
                && seq < prev
            {
                bail!("loaded observation rows were not ordered by seq");
            }
            max_seq = Some(seq);
            entries.push(value);
            seqs.push(seq);
            versions.push(next_engram_observation_version());
        }
        let next_seq = match max_seq {
            None => 0,
            Some(max) => {
                let next = max
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("persisted observation seq overflow"))?;
                if i64::try_from(next).is_err() {
                    bail!("persisted observation seq exceeds SQLite INTEGER range");
                }
                next
            }
        };
        Ok(Self {
            entries,
            seqs,
            versions,
            next_seq,
            log_version,
        })
    }

    /// Constructs a log from legacy inline `sessions.value_json` arrays,
    /// assigning sequential `seq = 0..len`.
    pub(crate) fn from_legacy(values: Vec<T>) -> Self {
        let len = values.len();
        let mut seqs = Vec::with_capacity(len);
        let mut versions = Vec::with_capacity(len);
        for index in 0..len {
            seqs.push(index as u64);
            versions.push(next_engram_observation_version());
        }
        Self {
            entries: values,
            seqs,
            versions,
            next_seq: len as u64,
            log_version: next_engram_observation_version(),
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        let next = seq
            .checked_add(1)
            .expect("observation sequence counter exhausted");
        assert!(
            i64::try_from(seq).is_ok(),
            "observation sequence counter exceeded SQLite INTEGER range"
        );
        self.next_seq = next;
        seq
    }

    pub(crate) fn as_slice(&self) -> &[T] {
        &self.entries
    }

    pub(crate) fn log_version(&self) -> u64 {
        self.log_version
    }

    pub(crate) fn iter_with_meta(&self) -> impl Iterator<Item = (&T, u64, u64)> {
        self.entries
            .iter()
            .zip(self.seqs.iter().copied())
            .zip(self.versions.iter().copied())
            .map(|((entry, seq), version)| (entry, seq, version))
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        self.entries.clear();
        self.seqs.clear();
        self.versions.clear();
        self.log_version = next_engram_observation_version();
    }

    #[cfg(test)]
    pub(crate) fn extend(&mut self, values: impl IntoIterator<Item = T>) {
        for value in values {
            self.push(value);
        }
    }

    #[cfg(test)]
    pub(crate) fn insert_at(&mut self, index: usize, value: T) {
        let mut rebuilt = std::mem::take(&mut self.entries);
        rebuilt.insert(index, value);
        let tail_start = index;
        let mut next_seq = if tail_start == 0 {
            0
        } else {
            self.seqs[tail_start - 1]
                .checked_add(1)
                .expect("observation sequence counter overflow")
        };
        self.seqs.truncate(tail_start);
        self.versions.truncate(tail_start);
        for _ in tail_start..rebuilt.len() {
            self.seqs.push(next_seq);
            self.versions.push(next_engram_observation_version());
            next_seq = next_seq
                .checked_add(1)
                .expect("observation sequence counter overflow");
        }
        self.next_seq = self.next_seq.max(next_seq);
        self.entries = rebuilt;
        self.log_version = next_engram_observation_version();
    }

    pub(crate) fn push(&mut self, value: T) {
        let seq = self.alloc_seq();
        let version = next_engram_observation_version();
        self.entries.push(value);
        self.seqs.push(seq);
        self.versions.push(version);
        self.log_version = version;
    }

    pub(crate) fn replace_at(&mut self, index: usize, value: T) {
        let version = next_engram_observation_version();
        self.entries[index] = value;
        self.versions[index] = version;
        self.log_version = version;
    }

    pub(crate) fn update_at(&mut self, index: usize, update: impl FnOnce(&mut T) -> bool) -> bool {
        if update(&mut self.entries[index]) {
            let version = next_engram_observation_version();
            self.versions[index] = version;
            self.log_version = version;
            true
        } else {
            false
        }
    }

    pub(crate) fn mutate_each(&mut self, mut update: impl FnMut(&mut T) -> bool) -> bool {
        let mut any_changed = false;
        for index in 0..self.entries.len() {
            if update(&mut self.entries[index]) {
                let version = next_engram_observation_version();
                self.versions[index] = version;
                self.log_version = version;
                any_changed = true;
            }
        }
        any_changed
    }

    pub(crate) fn remove_at(&mut self, index: usize) -> T {
        let removed = self.entries.remove(index);
        self.seqs.remove(index);
        self.versions.remove(index);
        self.log_version = next_engram_observation_version();
        removed
    }

    /// Retains entries for which `keep` returns `true`, preserving surviving
    /// `seq` and `version` values without touching unchanged rows.
    pub(crate) fn retain_tracked(&mut self, mut keep: impl FnMut(&T) -> bool) -> usize {
        let original_len = self.entries.len();
        let mut write = 0usize;
        for read in 0..original_len {
            if keep(&self.entries[read]) {
                if write != read {
                    self.entries.swap(write, read);
                    self.seqs.swap(write, read);
                    self.versions.swap(write, read);
                }
                write += 1;
            }
        }
        let removed = original_len - write;
        if removed > 0 {
            self.entries.truncate(write);
            self.seqs.truncate(write);
            self.versions.truncate(write);
            self.log_version = next_engram_observation_version();
        }
        removed
    }

    /// Replaces `position` in place and relocates it to the tail with a single
    /// fresh `seq` and `version`, leaving every other entry's `seq` and
    /// `version` untouched so settling an older retry ahead of a pending
    /// suffix never rewrites unchanged siblings.
    pub(crate) fn move_to_tail(&mut self, position: usize, value: T) {
        self.entries.remove(position);
        self.seqs.remove(position);
        self.versions.remove(position);
        let moved_seq = self.alloc_seq();
        let moved_version = next_engram_observation_version();
        self.entries.push(value);
        self.seqs.push(moved_seq);
        self.versions.push(moved_version);
        self.log_version = moved_version;
    }

    pub(crate) fn clone_values(&self) -> Vec<T>
    where
        T: Clone,
    {
        #[cfg(test)]
        if !self.entries.is_empty() {
            record_test_observation_persist_stat(|stats| {
                stats.history_body_clones += self.entries.len();
            });
        }
        self.entries.clone()
    }
}

impl<T: EngramObservationEntry> EngramObservationLog<T> {
    pub(crate) fn update_by_turn_ref(
        &mut self,
        turn_ref: &str,
        update: impl FnOnce(&mut T) -> bool,
    ) -> bool {
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.turn_ref() == turn_ref)
        else {
            return false;
        };
        self.update_at(index, update)
    }
}

#[derive(Debug)]
pub(crate) enum PersistedObservationRecord {
    ClosingJob(EngramRuntimeClosingJob),
    Report(EngramRuntimeObservationReport),
}

impl Clone for PersistedObservationRecord {
    fn clone(&self) -> Self {
        #[cfg(test)]
        record_test_observation_persist_stat(|stats| {
            stats.history_body_clones += 1;
        });
        match self {
            Self::ClosingJob(job) => Self::ClosingJob(job.clone()),
            Self::Report(report) => Self::Report(report.clone()),
        }
    }
}

impl PersistedObservationRecord {
    pub(crate) fn kind(&self) -> EngramObservationKind {
        match self {
            Self::ClosingJob(_) => EngramObservationKind::ClosingJob,
            Self::Report(_) => EngramObservationKind::Report,
        }
    }

    pub(crate) fn turn_ref(&self) -> &str {
        match self {
            Self::ClosingJob(job) => &job.trace.host_turn_ref,
            Self::Report(report) => &report.host_turn_ref,
        }
    }

    pub(crate) fn key(&self) -> EngramObservationKey {
        EngramObservationKey {
            kind: self.kind(),
            turn_ref: self.turn_ref().to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PersistedObservationUpsert {
    pub(crate) seq: u64,
    pub(crate) entry_version: u64,
    pub(crate) record: PersistedObservationRecord,
}

impl PersistedObservationUpsert {
    pub(crate) fn key(&self) -> EngramObservationKey {
        self.record.key()
    }
}

/// Captured observation persistence delta attached to a `PersistedSessionRecord`.
///
/// - `None` on a migrated clean session (0 history clones, 0 encodes, 0 SQLite
///   reads/writes).
/// - `Some(delta)` when migrating a legacy session (`full_replace = true`),
///   writing a full snapshot (`full_replace = true`), or writing per-key
///   upserts/deletes (`full_replace = false`).
#[derive(Clone, Debug)]
pub(crate) struct PersistedObservationDelta {
    pub(crate) incarnation: Arc<()>,
    pub(crate) full_replace: bool,
    pub(crate) captured_closing_log_version: u64,
    pub(crate) captured_report_log_version: u64,
    pub(crate) upserts: Vec<PersistedObservationUpsert>,
    pub(crate) deletes: Vec<EngramObservationKey>,
}

impl PersistedObservationDelta {
    /// Returns references to every closing job captured in this delta's upserts
    /// (dirty updates or migration image) so session-row rejection can notify
    /// `mark_closing_focus_row_refused` without cloning clean history or
    /// substituting live state.
    pub(crate) fn captured_closing_jobs(&self) -> Vec<&EngramRuntimeClosingJob> {
        self.upserts
            .iter()
            .filter_map(|upsert| match &upsert.record {
                PersistedObservationRecord::ClosingJob(job) => Some(job),
                PersistedObservationRecord::Report(_) => None,
            })
            .collect()
    }
}

/// Committed observation-table state owned by `StateInner` (never inside
/// `SessionRecord`, so whole-record clone-and-restore cannot revert it).
#[derive(Clone, Debug)]
pub(crate) struct SessionObservationPersistState {
    pub(crate) incarnation: Arc<()>,
    pub(crate) migrated_to_table: bool,
    pub(crate) committed_closing_log_version: u64,
    pub(crate) committed_report_log_version: u64,
    pub(crate) committed_entries: BTreeMap<EngramObservationKey, (u64, u64)>,
}

impl SessionObservationPersistState {
    pub(crate) fn new_migrated(
        incarnation: Arc<()>,
        closing_jobs: &EngramObservationLog<EngramRuntimeClosingJob>,
        reports: &EngramObservationLog<EngramRuntimeObservationReport>,
    ) -> Self {
        let mut committed_entries = BTreeMap::new();
        for (job, seq, version) in closing_jobs.iter_with_meta() {
            committed_entries.insert(
                EngramObservationKey::closing_job(job.turn_ref()),
                (seq, version),
            );
        }
        for (report, seq, version) in reports.iter_with_meta() {
            committed_entries.insert(
                EngramObservationKey::report(report.turn_ref()),
                (seq, version),
            );
        }
        Self {
            incarnation,
            migrated_to_table: true,
            committed_closing_log_version: closing_jobs.log_version(),
            committed_report_log_version: reports.log_version(),
            committed_entries,
        }
    }

    pub(crate) fn new_legacy(incarnation: Arc<()>) -> Self {
        Self {
            incarnation,
            migrated_to_table: false,
            committed_closing_log_version: 0,
            committed_report_log_version: 0,
            committed_entries: BTreeMap::new(),
        }
    }

    pub(crate) fn new_unpersisted(incarnation: Arc<()>) -> Self {
        Self {
            incarnation,
            migrated_to_table: true,
            committed_closing_log_version: 0,
            committed_report_log_version: 0,
            committed_entries: BTreeMap::new(),
        }
    }

    pub(crate) fn is_clean_for(
        &self,
        incarnation: &Arc<()>,
        closing_jobs: &EngramObservationLog<EngramRuntimeClosingJob>,
        reports: &EngramObservationLog<EngramRuntimeObservationReport>,
    ) -> bool {
        self.migrated_to_table
            && Arc::ptr_eq(&self.incarnation, incarnation)
            && self.committed_closing_log_version == closing_jobs.log_version()
            && self.committed_report_log_version == reports.log_version()
    }

    /// Computes the minimal delta to write in the next SQLite transaction.
    /// Returns `None` when the session is already migrated and neither log
    /// version has changed since the last verified commit.
    pub(crate) fn capture_delta(
        existing: Option<&Self>,
        incarnation: &Arc<()>,
        closing_jobs: &EngramObservationLog<EngramRuntimeClosingJob>,
        reports: &EngramObservationLog<EngramRuntimeObservationReport>,
    ) -> Option<PersistedObservationDelta> {
        let same_incarnation =
            existing.filter(|state| Arc::ptr_eq(&state.incarnation, incarnation));
        if let Some(state) = same_incarnation
            && state.is_clean_for(incarnation, closing_jobs, reports)
        {
            return None;
        }

        let (full_replace, committed_entries) = match same_incarnation {
            Some(state) if state.migrated_to_table => (false, Some(&state.committed_entries)),
            // Legacy unmigrated row, or a new/recreated incarnation with no
            // committed baseline yet: do an idempotent full replace of this
            // session's rows (0 upserts + clean delete for empty legacy).
            Some(_) => (true, None),
            None => {
                // Brand-new session never loaded from legacy SQLite and not
                // replacing a prior incarnation: if both logs are empty, no
                // observation table DML is needed; still record an ACK carrier
                // so post-commit seeds `engram_observation_persist`.
                if existing.is_none() && closing_jobs.is_empty() && reports.is_empty() {
                    return Some(PersistedObservationDelta {
                        incarnation: incarnation.clone(),
                        full_replace: false,
                        captured_closing_log_version: closing_jobs.log_version(),
                        captured_report_log_version: reports.log_version(),
                        upserts: Vec::new(),
                        deletes: Vec::new(),
                    });
                }
                (true, None)
            }
        };

        let mut upserts = Vec::new();
        let mut live_keys = std::collections::HashSet::new();

        for (job, seq, version) in closing_jobs.iter_with_meta() {
            let key = EngramObservationKey::closing_job(job.turn_ref());
            if !full_replace {
                live_keys.insert(key.clone());
                if committed_entries.and_then(|map| map.get(&key)) == Some(&(seq, version)) {
                    continue;
                }
            }
            #[cfg(test)]
            record_test_observation_persist_stat(|stats| {
                stats.history_body_clones += 1;
            });
            upserts.push(PersistedObservationUpsert {
                seq,
                entry_version: version,
                record: PersistedObservationRecord::ClosingJob(job.clone()),
            });
        }

        for (report, seq, version) in reports.iter_with_meta() {
            let key = EngramObservationKey::report(report.turn_ref());
            if !full_replace {
                live_keys.insert(key.clone());
                if committed_entries.and_then(|map| map.get(&key)) == Some(&(seq, version)) {
                    continue;
                }
            }
            #[cfg(test)]
            record_test_observation_persist_stat(|stats| {
                stats.history_body_clones += 1;
            });
            upserts.push(PersistedObservationUpsert {
                seq,
                entry_version: version,
                record: PersistedObservationRecord::Report(report.clone()),
            });
        }

        let mut deletes = Vec::new();
        if !full_replace && let Some(committed) = committed_entries {
            for key in committed.keys() {
                if !live_keys.contains(key) {
                    deletes.push(key.clone());
                }
            }
        }

        Some(PersistedObservationDelta {
            incarnation: incarnation.clone(),
            full_replace,
            captured_closing_log_version: closing_jobs.log_version(),
            captured_report_log_version: reports.log_version(),
            upserts,
            deletes,
        })
    }

    pub(crate) fn apply_committed(&mut self, delta: &PersistedObservationDelta) {
        if !Arc::ptr_eq(&self.incarnation, &delta.incarnation) {
            return;
        }
        if delta.full_replace {
            self.committed_entries.clear();
            for upsert in &delta.upserts {
                self.committed_entries
                    .insert(upsert.key(), (upsert.seq, upsert.entry_version));
            }
        } else {
            for key in &delta.deletes {
                self.committed_entries.remove(key);
            }
            for upsert in &delta.upserts {
                self.committed_entries
                    .insert(upsert.key(), (upsert.seq, upsert.entry_version));
            }
        }
        self.migrated_to_table = true;
        self.committed_closing_log_version = delta.captured_closing_log_version;
        self.committed_report_log_version = delta.captured_report_log_version;
    }

    /// The entire set of stored rows is uncertain, including whether any
    /// remain. The next write must replace it even if both live logs are empty.
    pub(crate) fn require_full_replace(&mut self) {
        self.migrated_to_table = false;
        self.committed_closing_log_version = 0;
        self.committed_report_log_version = 0;
    }

    /// Marks keys touched by an unverified/failed persist delta as uncertain so
    /// a commit-then-error tick cannot drop a later keyed delete (if COMMIT
    /// landed before post-commit verification failed) or skip a retry upsert
    /// (if the transaction rolled back before COMMIT).
    pub(crate) fn mark_uncertain(&mut self, delta: &PersistedObservationDelta) {
        if !Arc::ptr_eq(&self.incarnation, &delta.incarnation) {
            return;
        }
        if delta.full_replace {
            self.require_full_replace();
            return;
        }
        if delta.upserts.is_empty() && delta.deletes.is_empty() {
            return;
        }
        // Sentinel `(u64::MAX, 0)` never matches any live entry (`version >= 1`):
        // live keys are re-upserted on the next tick, while keys removed from
        // memory emit a keyed DELETE so an already-committed row cannot survive
        // as an orphan. Untouched keys keep their committed `(seq, version)`.
        for upsert in &delta.upserts {
            self.committed_entries.insert(upsert.key(), (u64::MAX, 0));
        }
        for key in &delta.deletes {
            self.committed_entries.insert(key.clone(), (u64::MAX, 0));
        }
        self.committed_closing_log_version = 0;
        self.committed_report_log_version = 0;
    }
}
