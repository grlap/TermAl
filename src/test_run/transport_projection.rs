// Test-run inputs of the existing state projection cache. The cut, not a
// revision shortcut or a second run index, owns each derived value. Consumers
// materialize it after dropping StateInner; serializing an action response
// uses the same cut as snapshots and the ordered broadcaster.

use crate::state::{AppState, ImmutableStateSnapshot, StateInner};
use crate::test_run::TestRunSummary;
use crate::test_run::compaction::{TestRunHistory, test_run_history_from_counts};
use crate::test_run::observations::TestRunHistoryCut;
use crate::test_run::overview::{SessionTestRunActivity, TestRunOverview, test_run_overview};
use crate::wire::StateSessionSummary;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

pub(crate) struct TestRunHistoryProjection {
    pub(crate) version: u64,
    pub(crate) cut: TestRunHistoryCut,
    pub(crate) value: std::sync::OnceLock<TestRunHistoryValue>,
    // Replaced projections with materialized values or replaced base cuts are
    // retired here under StateInner and dropped off-lock by `value()` or
    // `drain_retired_off_lock()`, keeping single-run updates from synchronously
    // freeing full history allocations while holding StateInner.
    retired: Mutex<Vec<Arc<TestRunHistoryProjection>>>,
    // Derived metadata DTOs only, never SessionRecord/runtime ownership.
    // Retaining the raw Arc prevents pointer reuse from masquerading as a hit.
    activity_rows: Mutex<HashMap<String, (Arc<StateSessionSummary>, Arc<StateSessionSummary>)>>,
}

pub(crate) struct TestRunHistoryValue {
    pub(crate) runs: Vec<TestRunSummary>,
    pub(crate) overview: TestRunOverview,
    pub(crate) activity: BTreeMap<String, SessionTestRunActivity>,
    pub(crate) compacted_history_by_project: BTreeMap<Option<String>, (usize, usize)>,
}

impl TestRunHistoryValue {
    pub(crate) fn history(&self, project: Option<&str>) -> TestRunHistory {
        test_run_history_from_counts(&self.compacted_history_by_project, &self.runs, project)
    }
}

impl TestRunHistoryProjection {
    pub(crate) fn drain_retired_off_lock(&self) {
        let retired = {
            let mut slot = self
                .retired
                .lock()
                .expect("test-run retired projection mutex poisoned");
            std::mem::take(&mut *slot)
        };
        drop(retired);
    }

    fn has_heavy_state_for_off_lock_drop(&self, replacement: &Self) -> bool {
        self.value.get().is_some()
            || !self.cut.shares_base(&replacement.cut)
            || !self
                .activity_rows
                .lock()
                .expect("test-run activity projection mutex poisoned")
                .is_empty()
    }

    pub(crate) fn value(&self) -> &TestRunHistoryValue {
        self.drain_retired_off_lock();
        self.value.get_or_init(|| {
            let (mut runs, compacted_history_by_project) =
                self.cut.project_history_with_compacted_counts_off_lock();
            let mut seen = HashSet::new();
            runs.retain(|run| seen.insert(run.run_id.clone()));
            let (overview, activity) = test_run_overview(
                &runs,
                self.cut.scanned_once(),
                self.version,
                &self.cut.attention_ids,
            );
            TestRunHistoryValue {
                runs,
                overview,
                activity,
                compacted_history_by_project,
            }
        })
    }

    fn session_with_activity(
        &self,
        raw: &Arc<StateSessionSummary>,
        activity: &SessionTestRunActivity,
    ) -> Arc<StateSessionSummary> {
        let mut rows = self
            .activity_rows
            .lock()
            .expect("test-run activity projection mutex poisoned");
        if let Some((saved_raw, enriched)) = rows.get(&raw.id) {
            if Arc::ptr_eq(saved_raw, raw) {
                return enriched.clone();
            }
        }
        let mut summary = (**raw).clone();
        summary.test_run_activity = SessionTestRunActivitySnapshot {
            source: None,
            wire: activity.clone(),
        };
        let enriched = Arc::new(summary);
        rows.insert(raw.id.clone(), (raw.clone(), enriched.clone()));
        enriched
    }
}

impl AppState {
    pub(crate) fn test_run_history_projection_locked(
        &self,
        inner: &StateInner,
    ) -> Arc<TestRunHistoryProjection> {
        let mut cache = inner
            .state_projection_cache
            .lock()
            .expect("projection cache mutex poisoned");
        if let Some(saved) = &cache.test_runs {
            if saved.cut.matches(inner) {
                return saved.clone();
            }
        }
        // Exact row and association validation includes unstamped mutations.
        // Initial capture is O(history) handle/value copying; no summary
        // construction, canonical merge, or sorting runs under this guard.
        let cut = match &cache.test_runs {
            Some(saved) => TestRunHistoryCut::capture_from(inner, &saved.cut),
            None => TestRunHistoryCut::capture(inner),
        };
        cache.test_run_version = cache
            .test_run_version
            .checked_add(1)
            .expect("test-run projection version exhausted");
        let projection = Arc::new(TestRunHistoryProjection {
            version: cache.test_run_version,
            cut,
            value: std::sync::OnceLock::new(),
            retired: Mutex::new(Vec::new()),
            activity_rows: Mutex::new(HashMap::new()),
        });
        let mut retired = Vec::new();
        if let Some(old) = cache.test_runs.replace(projection.clone()) {
            {
                let mut old_retired = old
                    .retired
                    .lock()
                    .expect("test-run retired projection mutex poisoned");
                retired.append(&mut *old_retired);
            }
            if old.has_heavy_state_for_off_lock_drop(&projection) {
                retired.push(old);
            }
        }
        const MAX_RETIRED_PROJECTIONS: usize = 4;
        if retired.len() > MAX_RETIRED_PROJECTIONS {
            let overflow = retired.len() - MAX_RETIRED_PROJECTIONS;
            retired.drain(..overflow);
        }
        if !retired.is_empty() {
            *projection
                .retired
                .lock()
                .expect("test-run retired projection mutex poisoned") = retired;
        }
        projection
    }
}

// A lazy wire value lets existing action-response builders capture while
// locked without making them project history there. Deserialized remote
// values never acquire local authority or join this cache.
#[derive(Clone, Default)]
pub(crate) struct TestRunOverviewSnapshot {
    pub(crate) source: Option<Arc<TestRunHistoryProjection>>,
    pub(crate) wire: TestRunOverview,
}

impl TestRunOverviewSnapshot {
    pub(crate) fn captured(source: Arc<TestRunHistoryProjection>) -> Self {
        Self {
            source: Some(source),
            wire: TestRunOverview::default(),
        }
    }

    pub(crate) fn get(&self) -> &TestRunOverview {
        self.source
            .as_ref()
            .map_or(&self.wire, |source| &source.value().overview)
    }
}

impl Serialize for TestRunOverviewSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.get().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TestRunOverviewSnapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            source: None,
            wire: TestRunOverview::deserialize(deserializer)?,
        })
    }
}

#[derive(Clone, Default)]
pub(crate) struct SessionTestRunActivitySnapshot {
    pub(crate) source: Option<(Arc<TestRunHistoryProjection>, String)>,
    pub(crate) wire: SessionTestRunActivity,
}

impl SessionTestRunActivitySnapshot {
    pub(crate) fn captured(source: Arc<TestRunHistoryProjection>, session: &str) -> Self {
        Self {
            source: Some((source, session.to_owned())),
            wire: SessionTestRunActivity::default(),
        }
    }

    pub(crate) fn get(&self) -> &SessionTestRunActivity {
        self.source
            .as_ref()
            .and_then(|(source, id)| source.value().activity.get(id))
            .unwrap_or(&self.wire)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.get() == &SessionTestRunActivity::default()
    }
}

impl std::fmt::Debug for SessionTestRunActivitySnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionTestRunActivitySnapshot")
            .field("captured", &self.source.is_some())
            .finish_non_exhaustive()
    }
}

impl Serialize for SessionTestRunActivitySnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.get().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SessionTestRunActivitySnapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            source: None,
            wire: SessionTestRunActivity::deserialize(deserializer)?,
        })
    }
}

#[derive(Clone, Default)]
pub(crate) struct TestRunActivitiesSnapshot {
    pub(crate) source: Option<Arc<TestRunHistoryProjection>>,
    pub(crate) wire: BTreeMap<String, SessionTestRunActivity>,
}

impl Serialize for TestRunActivitiesSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.source
            .as_ref()
            .map_or(&self.wire, |source| &source.value().activity)
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TestRunActivitiesSnapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            source: None,
            wire: BTreeMap::deserialize(deserializer)?,
        })
    }
}

impl ImmutableStateSnapshot {
    // Diff rows use the ordinary session cache Arcs when activity is absent.
    // Only sessions with running owned/notify work need an enriched row.
    // Last activity disappearing compares an old enriched Arc with the plain
    // successor, so the diff clears it rather than leaving a stale badge.
    pub(crate) fn prepare_test_run_activity(&mut self) {
        let Some(source) = self.header.test_run_overview.source.as_ref() else {
            return;
        };
        let activity = &source.value().activity;
        for row in &mut self.sessions {
            if let Some(value) = activity.get(&row.id) {
                if row.test_run_activity.source.is_none() && row.test_run_activity.wire == *value {
                    continue;
                }
                *row = source.session_with_activity(row, value);
            }
        }
    }
}
