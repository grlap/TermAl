// Bounded diagnostic facts captured before watcher queueing/conversion.
// These clocks describe receipt and processing, never the time of the write.
// They do not authorize a source-event exemption or identify an OS writer.

use super::*;
#[derive(Clone, Copy)]
pub(crate) struct WorkspaceWatchObservation {
    pub(crate) observed: u64,
    pub(crate) received_at: std::time::Instant,
    pub(crate) observed_at: chrono::DateTime<chrono::Utc>,
    pub(crate) kind: notify::EventKind,
    pub(crate) tracker: Option<usize>,
    pub(crate) pid: Option<u32>,
    pub(crate) rescan: bool,
    pub(crate) info_present: bool,
    source_present: bool,
    path_count: usize,
}

impl WorkspaceWatchObservation {
    pub(crate) fn capture(event: &notify::Event) -> Self {
        // Info/source are backend-supplied strings. Retain their presence,
        // not their contents (which can contain paths or private details).
        Self {
            observed: engram_interference_tick(),
            received_at: std::time::Instant::now(),
            observed_at: chrono::Utc::now(),
            kind: event.kind,
            tracker: event.tracker(),
            pid: event.attrs.process_id(),
            rescan: event.need_rescan(),
            info_present: event.info().is_some(),
            source_present: event.source().is_some(),
            path_count: event.paths.len(),
        }
    }

    pub(crate) fn processing(&self, processed: u64, started_at: std::time::Instant) -> String {
        let tracker = self.tracker.map(|id| id.to_string());
        let pid = self.pid.map(|id| id.to_string());
        format!(
            "raw_kind={:?} tracker={} rescan={} writer_pid={} info_present={} source_present={} raw_paths={} observed={} observed_at={} processed={} converted={} queue_us={}",
            self.kind,
            tracker.as_deref().unwrap_or("unknown"),
            self.rescan,
            pid.as_deref().unwrap_or("unknown"),
            self.info_present,
            self.source_present,
            self.path_count,
            self.observed,
            self.observed_at
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            processed,
            engram_interference_tick(),
            started_at
                .saturating_duration_since(self.received_at)
                .as_micros()
                .min(u64::MAX as u128),
        )
    }
}

#[cfg(test)]
pub(crate) fn workspace_watch_unknown_observation() -> String {
    format!(
        "raw_kind=unknown observed=unknown writer_pid=unknown processed={} queue_us=unknown",
        engram_interference_tick(),
    )
}

pub(crate) const WORKSPACE_WATCH_PROVENANCE_LIMIT: usize = 1400;

#[cfg(test)]
thread_local! {
    static TEST_WORKSPACE_WATCH_DIAGNOSTICS: std::cell::RefCell<VecDeque<String>> =
        const { std::cell::RefCell::new(VecDeque::new()) };
}

#[cfg(test)]
pub(crate) fn take_workspace_watch_diagnostics() -> Vec<String> {
    TEST_WORKSPACE_WATCH_DIAGNOSTICS.with(|lines| lines.borrow_mut().drain(..).collect())
}

impl AppState {
    pub(crate) fn process_workspace_dirty_batch(
        &self,
        batch: Vec<(PathBuf, WorkspaceDirtyFact)>,
    ) -> Vec<WorkspaceFileChangeEvent> {
        if batch.is_empty() {
            return Vec::new();
        }
        let roots = collect_workspace_file_watch_scopes(self)
            .into_iter()
            .map(|scope| scope.root_path)
            .collect::<Vec<_>>();
        let processed = engram_interference_tick();
        let started_at = std::time::Instant::now();
        let mut publication = Vec::new();
        // Aggregate scratch overflow diagnostics per root (or global budget)
        // per drain batch: `(collapsed_facts, min_first_order, max_last_order)`.
        let mut scratch_overflows: BTreeMap<Option<PathBuf>, (usize, u64, u64)> = BTreeMap::new();
        let record_scratch_overflow =
            |map: &mut BTreeMap<Option<PathBuf>, (usize, u64, u64)>,
             key: Option<PathBuf>,
             fact: WorkspaceDirtyFact| {
                map.entry(key)
                    .and_modify(|(count, first, last)| {
                        *count += 1;
                        *first = (*first).min(fact.first.order);
                        *last = (*last).max(fact.last.order);
                    })
                    .or_insert((1, fact.first.order, fact.last.order));
            };
        for (path, fact) in batch {
            // Re-resolving scopes cannot erase the ingress coverage of a
            // removed selected root. Unknown ingress scopes still use the
            // current-state ignore decision.
            let class = if fact.covers_watched_root {
                WorkspaceEventClass::Observe
            } else {
                workspace_file_event_classification(&path, &roots, &[])
            };
            if class == WorkspaceEventClass::Ignored {
                continue;
            }
            let scratch_only =
                fact.scratch_alias_only || matches!(class, WorkspaceEventClass::RootScratch(_));
            let mut forward_path = path.clone();
            if scratch_only {
                let normalized = normalize_user_facing_path(&path);
                let matched_root = match &class {
                    WorkspaceEventClass::RootScratch(root) => Some(root),
                    _ => roots
                        .iter()
                        .filter(|root| normalized.starts_with(root))
                        .max_by_key(|root| root.components().count()),
                };
                let Some(root) = matched_root else {
                    if fact.scratch_collapsed {
                        record_scratch_overflow(&mut scratch_overflows, None, fact);
                    }
                    continue;
                };
                if fact.scratch_collapsed {
                    record_scratch_overflow(&mut scratch_overflows, Some(root.clone()), fact);
                }
                if !workspace_scratch_path_may_alias(&normalized, root) {
                    continue;
                }
                // If pure budget coalescing collapsed delivered descendant
                // writes onto a stable symlink/junction node itself (with no
                // direct namespace change on the link in this batch), resolve
                // the link target so Engram routes the collapsed descendant
                // writes to the aliased subtree instead of exempting the link's
                // `.tmp` parent. If a namespace event (such as a rename
                // retargeting the link from A to B) arrived on the link in the
                // same batch, keep the un-canonicalized link path and rely on
                // the `scratch_overflow` loss diagnostic rather than
                // misattributing the earlier descendant writes to target B.
                if fact.scratch_collapsed && !fact.scratch_namespace_event {
                    if let Ok(resolved) = fs::canonicalize(&normalized) {
                        forward_path = normalize_user_facing_path(&resolved);
                    }
                }
            }
            if !scratch_only
                && fact.kind != WorkspaceFileChangeKind::Subtree
                && fact
                    .raw_kind
                    .as_ref()
                    .is_some_and(|kind| workspace_directory_metadata_hint(kind, &path))
            {
                continue;
            }
            let observation = fact
                .observation
                .map(|raw| raw.processing(processed, started_at))
                .unwrap_or_else(|| {
                    "raw_kind=unknown observed=unknown writer_pid=unknown".to_owned()
                });
            let facts = format!(
                "{} coalesced=true first_order={} last_order={} subtree={}",
                observation,
                fact.first.order,
                fact.last.order,
                fact.kind == WorkspaceFileChangeKind::Subtree
            );
            // No scope fan-out: consumers match the source path themselves.
            let changes = workspace_file_changes_from_path(&forward_path, fact.kind, &[]);
            // Keep each interval: a late arrival for a different path must not
            // cancel a pre-launch exemption for this path.
            self.engram_host()
                .observed_workspace_files_changed(&changes, &facts, Some(fact.last));
            if !scratch_only {
                publication.extend(changes);
            }
        }
        if !scratch_overflows.is_empty() {
            let diagnostics = scratch_overflows
                .into_iter()
                .map(|(root_opt, (collapsed_facts, first_order, last_order))| match root_opt {
                    Some(root) => {
                        let scope_idx = roots
                            .iter()
                            .position(|known| known == &root)
                            .map(|idx| idx.to_string())
                            .unwrap_or_else(|| "unknown".to_owned());
                        let root_key: String = engram_path_key(&root).chars().take(256).collect();
                        format!(
                            "scratch_overflow scope_idx={} root_key={} collapsed_facts={} first_order={} last_order={} detail_lost=true",
                            scope_idx, root_key, collapsed_facts, first_order, last_order
                        )
                    }
                    None => format!(
                        "scratch_overflow scope_idx=global root_key=budget_exhausted collapsed_facts={} first_order={} last_order={} detail_lost=true",
                        collapsed_facts, first_order, last_order
                    ),
                })
                .collect();
            self.publish_workspace_watch_diagnostics(diagnostics);
        }
        let publication = self.filter_workspace_publication(publication);
        self.record_active_turn_file_changes(&publication);
        self.publish_workspace_files_changed(publication.clone());
        publication
    }

    pub(crate) fn publish_workspace_watch_diagnostics(&self, diagnostics: Vec<String>) {
        #[cfg(test)]
        assert!(self.inner.is_not_held_by_current_thread_for_test());
        for diagnostic in diagnostics {
            debug_assert!(diagnostic.len() <= WORKSPACE_WATCH_PROVENANCE_LIMIT);
            eprintln!("file watch> {diagnostic}");
            #[cfg(test)]
            TEST_WORKSPACE_WATCH_DIAGNOSTICS.with(|lines| {
                let mut lines = lines.borrow_mut();
                if lines.len() == 8 {
                    lines.pop_front();
                }
                lines.push_back(diagnostic);
            });
        }
    }

    // Test entrypoint through the production ingress, drain and handoff.
    // UI publication/coalescing remains owned by the watcher loop. `arrival`
    // is when the notification reached the host, taken in the notify callback
    // (`EngramHost::watcher_arrival_now`); the Engram fence orders it against
    // a check's launch. The observation stays diagnostic only.
    #[cfg(test)]
    pub(crate) fn process_workspace_watch_event(
        &self,
        event: &notify::Event,
        observation: &WorkspaceWatchObservation,
        arrival: EngramWatcherArrival,
        scopes: &[WorkspaceFileWatchScope],
    ) -> Vec<WorkspaceFileChangeEvent> {
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
        let (live_roots, has_active_checks) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            (
                Arc::clone(&inner.workspace_watch_live_roots),
                Arc::clone(&inner.workspace_watch_has_active_checks),
            )
        };
        pending.live_watch_roots = Some(live_roots);
        pending.has_active_engram_checks = Some(has_active_checks);
        pending.ingest_observed(
            Ok(event.clone()),
            arrival,
            std::time::Instant::now(),
            Some(*observation),
        );
        self.process_workspace_dirty_batch(pending.take())
    }
}
