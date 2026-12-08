// Owns exact GET selection against a captured registration content fence.
// Does not publish the index, scan history, or decide persistence durability.
// Split from test_runs_api.rs so native filesystem checks stay off the state lock.

use crate::state::AppState;
use crate::test_run::compaction::test_run_unavailable_artifact;
use crate::test_run::observations::test_run_enrich_artifact_summary;
use crate::test_run::registration::{
    TestRunRegistration, TestRunRegistrationDiagnostics, test_run_registered_fallback,
    test_run_registration_view,
};
use crate::test_runs::{TestRunSummary, test_run_effective_project_id};
use crate::test_runs_disk::TestRunDisk;
use crate::wire::ApiError;
use anyhow::Result;
use std::fs;
use std::sync::Arc;
pub(crate) struct TestRunExactQuery {
    pub(crate) run: TestRunSummary,
    pub(crate) disk: Option<Arc<TestRunDisk>>,
    pub(crate) request_identity: Option<String>,
    /// Whether the durable registration this answer was served from bound
    /// the run to work: read inside the same fence as the answer, so a
    /// registration still being published binds nothing yet.
    pub(crate) registration_bound: bool,
}

#[cfg(test)]
thread_local! {
    // Controlled supersession while the native identity check is off-lock.
    pub(crate) static TEST_TEST_RUN_QUERY_CANONICALIZED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

// Called on the blocking pool. Display keys are unsuitable here: Unix names
// can contain literal backslashes and distinct bytes with the same lossy text.
pub(crate) fn test_run_registered_disk_matches(
    row: &TestRunRegistration,
    disk: &TestRunDisk,
) -> bool {
    row.run_id == disk.run_id
        && disk.request_identity.as_ref() == Some(&row.request_identity)
        && disk.owner.as_deref() == Some(row.initiating_session_id.as_str())
        && disk.owner.as_deref() == Some(row.owning_session_id.as_str())
        && disk.started_at == row.started_at
        && fs::canonicalize(&row.run_directory)
            .ok()
            .zip(fs::canonicalize(&disk.run_dir).ok())
            .is_some_and(|(registered, indexed)| registered == indexed)
}

pub(crate) fn test_run_exact_query(
    state: &AppState,
    run_id: &str,
    diagnostics: &mut TestRunRegistrationDiagnostics,
) -> Result<Option<TestRunExactQuery>, ApiError> {
    // Capture the durable content fence before selecting an index candidate.
    let (registration, durable, entry) = {
        let inner = diagnostics.lock(&state.inner);
        (
            inner.test_run_registrations.get(run_id).cloned(),
            inner.test_runs.registered.contains(run_id),
            inner.test_runs.find(run_id).cloned(),
        )
    };
    let matches = entry.as_ref().is_some_and(|entry| {
        registration
            .as_ref()
            .is_none_or(|row| test_run_registered_disk_matches(row, &entry.disk))
    });
    #[cfg(test)]
    if let Some(changed) = TEST_TEST_RUN_QUERY_CANONICALIZED.with(|slot| slot.borrow_mut().take()) {
        changed();
    }
    let inner = diagnostics.lock(&state.inner);
    let same_registration = match (
        inner.test_run_registrations.get(run_id),
        registration.as_ref(),
    ) {
        (Some(actual), Some(expected)) => actual.matches_registration_snapshot(expected),
        (None, None) => true,
        _ => false,
    };
    if !same_registration || inner.test_runs.registered.contains(run_id) != durable {
        return Err(ApiError::conflict(
            "test run registration changed during query; retry",
        ));
    }
    let registration_bound = durable
        && registration
            .as_ref()
            .is_some_and(|row| row.work_binding.is_some());
    let indexed = inner.test_runs.find(run_id);
    let same_index = match (&entry, indexed) {
        (Some(before), Some(now)) => Arc::ptr_eq(&before.disk, &now.disk),
        (None, None) => true,
        _ => false,
    };
    if matches && same_index {
        let entry = indexed.expect("matching captured index entry");
        let mut run = entry.summary.clone();
        run.registration = test_run_registration_view(&inner, &entry.disk);
        run.project_id = test_run_effective_project_id(&inner, entry);
        test_run_enrich_artifact_summary(&inner, &mut run, Some(&entry.disk));
        return Ok(Some(TestRunExactQuery {
            run,
            disk: Some(entry.disk.clone()),
            request_identity: entry.disk.request_identity.clone(),
            registration_bound,
        }));
    }
    if let Some(row) = &registration {
        // A different indexed copy never shadows the acknowledged locator.
        let mut run = test_run_unavailable_artifact(test_run_registered_fallback(&inner, row));
        test_run_enrich_artifact_summary(&inner, &mut run, None);
        return Ok(Some(TestRunExactQuery {
            run,
            disk: None,
            request_identity: Some(row.request_identity.clone()),
            registration_bound,
        }));
    }
    if !same_index {
        return Err(ApiError::conflict(
            "test run index changed during query; retry",
        ));
    }
    Ok(None)
}
