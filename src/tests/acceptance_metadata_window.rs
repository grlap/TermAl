// Full committed-input evaluation requests through the real metadata owner.
// Only subprocess completion and tracker replies are scripted; executable
// custody, source parsing, revalidation and evaluator admission stay real.
use super::*;
use crate::tests::engram_source_owner::source_owner_reply;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct ProbeTrace {
    expired: AtomicBool,
    metadata_calls: AtomicUsize,
    revalidations: AtomicUsize,
    final_sources: AtomicUsize,
    tracker_phases: Mutex<Vec<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceReply {
    Success,
    ExpireMetadata,
    ExpireFinal,
}

fn request_with_metadata_reply(
    reply: SourceReply,
) -> (
    Result<AcceptanceEvaluationRequestResponse, ApiError>,
    AppState,
    Arc<ProbeTrace>,
) {
    let _clock = SourceTestClock::frozen();
    let started = engram_source_now();
    let (state, parent, _store, named_root, head) =
        named_root_parent_committed_with(|worktree, root| {
            // Materialize the committed linked worktree seed and bind the actual
            // checkout just created without running the production root-admission
            // probe during test setup.
            let checkout = fs::canonicalize(worktree).unwrap();
            let common = engram_source_root_common_dir(&checkout).unwrap();
            assert_eq!(common, fs::canonicalize(root.join(".git")).unwrap());
            (
                checkout.to_string_lossy().into_owned(),
                engram_exact_path_key(&common),
            )
        });
    acceptance_owner_reports(&state, &parent, &named_root, Vec::new(), Vec::new());
    let transport = install_sighting_transport(&state, &named_root, 1, json!({"state":"absent"}));
    let registration = if reply == SourceReply::ExpireFinal {
        source_record_compatibility::register_owner_run(
            &state,
            &parent,
            &named_root,
            &head,
            "passed",
            Some("received"),
        )
    } else {
        let registration = register_committed_run(
            &state,
            &parent,
            &named_root,
            committed_results("passed", input_record(&head, "clean")),
        );
        host_observed(&state, &registration, &head, acknowledged("received"));
        registration
    };
    let trace = Arc::new(ProbeTrace::default());
    let original_capture = state
        .inner
        .lock()
        .unwrap()
        .test_acceptance_source_owner_capture
        .clone()
        .unwrap();
    let original_final = state
        .inner
        .lock()
        .unwrap()
        .test_observation_source_owner
        .clone()
        .unwrap();
    let deadline = started + acceptance_evaluation_request_tracker_budget();
    {
        let observed = trace.clone();
        state
            .inner
            .lock()
            .unwrap()
            .test_native_source_owner_metadata =
            Some(Arc::new(move |state, session, caller_deadline| {
                assert_eq!(
                    caller_deadline, deadline,
                    "the request deadline is never refreshed"
                );
                state.source_owner_metadata_snapshot_with(
                    session,
                    caller_deadline,
                    |_, _, args, until, _| {
                        assert_eq!(args[0], "source");
                        assert_eq!(until, deadline);
                        observed.metadata_calls.fetch_add(1, Ordering::SeqCst);
                        if reply == SourceReply::ExpireMetadata {
                            observed.expired.store(true, Ordering::SeqCst);
                            anyhow::bail!("source observation deadline exceeded");
                        }
                        Ok(source_owner_reply(args))
                    },
                )
            }));
        let observed = trace.clone();
        state
            .inner
            .lock()
            .unwrap()
            .test_acceptance_source_owner_capture =
            Some(Arc::new(move |binary, cwd, args, until, limit| {
                assert_eq!(
                    until, deadline,
                    "preflight source revalidation keeps its original window"
                );
                observed.revalidations.fetch_add(1, Ordering::SeqCst);
                original_capture(binary, cwd, args, until, limit)
            }));
        let observed = trace.clone();
        state.inner.lock().unwrap().test_observation_source_owner =
            Some(Arc::new(move |binary, cwd, args, until, limit| {
                if args[0] == "source" {
                    assert_eq!(
                        engram_source_now(),
                        started,
                        "final worker uses the request clock"
                    );
                    let final_budget = SOURCE_READ_TIMEOUT
                        .max(ENGRAM_SOURCE_COMMAND_BUDGET)
                        .max(ENGRAM_SOURCE_PROCESS_BUDGET);
                    assert_eq!(until, started + final_budget);
                    observed.final_sources.fetch_add(1, Ordering::SeqCst);
                    if reply == SourceReply::ExpireFinal {
                        anyhow::bail!("final source observation deadline exceeded");
                    }
                }
                original_final(binary, cwd, args, until, limit)
            }));
    }
    let reader = independent_reader();
    let observed = trace.clone();
    let clock = trace.clone();
    let response = state.request_acceptance_evaluation_until(
        &parent,
        evaluation_request(Some(Agent::Codex)),
        move |connection, args, timeout| {
            let phase = if args.iter().any(|arg| arg == "held") {
                "held"
            } else if args.iter().any(|arg| arg == "--full") {
                "full"
            } else if args.first().map(String::as_str) == Some("control-policy") {
                "policy"
            } else if args.iter().any(|arg| arg == "inspect") {
                "core"
            } else {
                "show"
            };
            observed
                .tracker_phases
                .lock()
                .unwrap()
                .push(phase.to_owned());
            reader(connection, args, timeout)
        },
        deadline,
        move || {
            if clock.expired.load(Ordering::SeqCst) {
                deadline
            } else {
                started
            }
        },
    );
    if let Ok(AcceptanceEvaluationRequestResponse::Spawned { delegation, .. }) = &response {
        assert_judges_the_admitted_commit(
            delegation
                .delegation
                .acceptance_evaluation
                .as_ref()
                .unwrap(),
            &registration,
            &named_root,
            &head,
            "completed source observation",
        );
    }
    assert_eq!(sighting_reads(&transport), 0, "no sighting fallback");
    (response, state, trace)
}

#[test]
fn completed_metadata_allows_revalidation_and_spawns_one_evaluator() {
    let (response, state, trace) = request_with_metadata_reply(SourceReply::Success);
    assert!(matches!(
        response.unwrap(),
        AcceptanceEvaluationRequestResponse::Spawned { .. }
    ));
    assert_eq!(
        trace.metadata_calls.load(Ordering::SeqCst),
        2,
        "bootstrap and preflight recheck, no resend"
    );
    assert_eq!(trace.revalidations.load(Ordering::SeqCst), 2);
    assert_eq!(trace.final_sources.load(Ordering::SeqCst), 1);
    assert_eq!(state.inner.lock().unwrap().delegations.len(), 1);
    assert_eq!(
        trace.tracker_phases.lock().unwrap().as_slice(),
        ["core", "show", "held", "full", "show", "core", "policy"]
    );
}

#[test]
fn source_timeout_at_the_request_deadline_leaves_the_scan_incomplete_without_an_evaluator() {
    let (response, state, trace) = request_with_metadata_reply(SourceReply::ExpireMetadata);
    let error = response
        .err()
        .expect("an expired source call cannot establish an observation");
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error
            .message
            .starts_with("committed_input_scan_incomplete:"),
        "{}",
        error.message
    );
    assert_eq!(
        trace.metadata_calls.load(Ordering::SeqCst),
        1,
        "no timeout resend"
    );
    assert_eq!(trace.revalidations.load(Ordering::SeqCst), 0);
    assert_eq!(trace.final_sources.load(Ordering::SeqCst), 0);
    assert!(state.inner.lock().unwrap().delegations.is_empty());
}

#[test]
fn final_source_expiry_after_committed_preflight_refuses_the_evaluator() {
    let (response, state, trace) = request_with_metadata_reply(SourceReply::ExpireFinal);
    let error = response
        .err()
        .expect("the recorded source requires a final measurement");
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert_eq!(
        error.message,
        "the admitted source could not be captured; no evaluator was started"
    );
    assert_eq!(trace.metadata_calls.load(Ordering::SeqCst), 2);
    assert_eq!(trace.revalidations.load(Ordering::SeqCst), 2);
    assert_eq!(trace.final_sources.load(Ordering::SeqCst), 1);
    assert!(state.inner.lock().unwrap().delegations.is_empty());
}
