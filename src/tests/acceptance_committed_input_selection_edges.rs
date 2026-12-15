// Retained-history, scan-bound and between-read selection regressions.
use super::*;

fn passed_baseline() -> (AppState, String, String, String, TestRunRegistration) {
    let (state, parent, _store, named_root, head) = named_root_parent_committed();
    register_committed_run(
        &state,
        &parent,
        &named_root,
        committed_results("passed", input_record(&head, "clean")),
    );
    state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .get_mut(COMMITTED_RUN_ID)
        .unwrap()
        .registered_at = "2026-10-30T09:59:58.000Z".to_owned();
    let registration = current_registration(&state);
    host_observed(&state, &registration, &head, acknowledged("settled"));
    assert_eq!(
        decide(&state, &parent),
        Ok(AcceptanceCommittedInputDecision::Admitted(
            AcceptanceCommittedInputAdmission {
                recorded_source: None,
                run_id: COMMITTED_RUN_ID.to_owned(),
                commit: head.clone()
            }
        )),
        "the older PASS admits before the new boundary exists"
    );
    let acknowledged = current_registration(&state);
    assert!(
        acknowledged.verification_record.is_some(),
        "the returned baseline includes the host's receipt"
    );
    (state, parent, named_root, head, acknowledged)
}

pub(super) fn pending_results(run_id: &str, head: &str) -> Value {
    let mut results = committed_results("passed", input_record(head, "clean"));
    results["runId"] = json!(run_id);
    results["state"] = json!("running");
    results["ended"] = Value::Null;
    results["stages"] = json!([]);
    results["input"]["after"] = Value::Null;
    results["input"]["outcome"] = Value::Null;
    results["input"]["eligible"] = Value::Null;
    results
}

fn register_newer(
    state: &AppState,
    parent: &str,
    root: &str,
    results: Value,
) -> TestRunRegistration {
    let id = results["runId"].as_str().unwrap().to_owned();
    register_committed_run_as(state, parent, root, &id, results);
    state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .get_mut(&id)
        .unwrap()
        .registered_at = "2026-10-30T09:59:59.000Z".to_owned();
    state.inner.lock().unwrap().test_run_registrations[&id].clone()
}

#[test]
fn a_terminal_failure_before_input_capture_does_not_supersede_an_older_pass() {
    for explicit_null_timestamps in [false, true] {
        let (state, parent, root, head, older) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        let mut results = never_started_results("input capture failed", &head);
        results["runId"] = json!("test-before-input-failed");
        if explicit_null_timestamps {
            results["stages"][0]["started"] = Value::Null;
            results["stages"][0]["ended"] = Value::Null;
        }
        register_newer(&state, &parent, &root, results);
        assert_eq!(
            decide(&state, &parent),
            Ok(AcceptanceCommittedInputDecision::Admitted(
                AcceptanceCommittedInputAdmission {
                    recorded_source: None,
                    run_id: older.run_id,
                    commit: head,
                }
            ))
        );
        assert!(matches!(
            request(&state, &parent).unwrap_or_else(|error| panic!("{}", error.message)),
            AcceptanceEvaluationRequestResponse::Spawned { .. }
        ));
        assert_eq!(sighting_reads(&transport), 0);
    }
}

#[test]
fn ambiguous_missing_input_results_do_not_expose_an_older_pass() {
    for case in [
        "null input",
        "malformed input",
        "started stage",
        "finished stage",
        "completed stage without timestamps",
        "missing stages",
        "empty stages",
        "null stages",
        "malformed stages",
        "missing terminal time",
        "null terminal time",
        "empty terminal time",
        "successful exit",
        "missing exit",
        "successful result",
    ] {
        let (state, parent, root, head, _) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        let mut results = never_started_results("input capture failed", &head);
        results["runId"] = json!("test-ambiguous-before-input");
        match case {
            "null input" => results["input"] = Value::Null,
            "malformed input" => results["input"] = json!({"kind":"commit"}),
            "started stage" => results["stages"][0]["started"] = json!("2026-10-30T10:00:00Z"),
            "finished stage" => results["stages"][0]["ended"] = json!("2026-10-30T10:00:01Z"),
            "completed stage without timestamps" => results["stages"][0]["state"] = json!("failed"),
            "missing stages" => {
                results.as_object_mut().unwrap().remove("stages");
            }
            "empty stages" => results["stages"] = json!([]),
            "null stages" => results["stages"] = Value::Null,
            "malformed stages" => results["stages"] = json!([null]),
            "missing terminal time" => {
                results.as_object_mut().unwrap().remove("ended");
            }
            "null terminal time" => results["ended"] = Value::Null,
            "empty terminal time" => results["ended"] = json!(""),
            "successful exit" => results["exitCode"] = json!(0),
            "missing exit" => {
                results.as_object_mut().unwrap().remove("exitCode");
            }
            "successful result" => results["state"] = json!("passed"),
            _ => unreachable!(),
        }
        register_newer(&state, &parent, &root, results);
        assert_refused_without_a_sighting(
            &transport,
            decide(&state, &parent),
            "committed_input_scan_incomplete",
            case,
        );
        let error = refusal(&state, request(&state, &parent), case);
        assert!(error.message.starts_with("committed_input_scan_incomplete"));
        assert_eq!(sighting_reads(&transport), 0, "{case}");
    }
}

#[test]
fn pending_results_are_observed_again_before_an_older_pass_is_selected() {
    let mut outcomes = Vec::new();
    for case in ["failed", "ineligible", "unacknowledged", "missing"] {
        let (state, parent, root, head, _) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        let newer = register_newer(
            &state,
            &parent,
            &root,
            pending_results("test-pending", &head),
        );
        let path = PathBuf::from(&newer.run_directory).join("results.json");
        let expected = match case {
            "missing" => AcceptanceCommittedInputRefusal::ScanIncomplete(
                AcceptanceCommittedInputScanIncomplete::UnreadableOrIncoherentResults {
                    run_id: newer.run_id.clone(),
                    detail: "results.json is missing, unreadable, malformed, or oversized",
                    scanned: 2,
                    total: 2,
                },
            ),
            "unacknowledged" => AcceptanceCommittedInputRefusal::RecordNotAcknowledged {
                run_id: newer.run_id.clone(),
                commit: head.clone(),
                state: "the host has received no receipt for it".to_owned(),
            },
            _ => AcceptanceCommittedInputRefusal::NoEligibleRun {
                commit: head.clone(),
            },
        };
        TEST_ACCEPTANCE_COMMITTED_INPUT_BEFORE_SELECTION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                if case == "missing" {
                    fs::remove_file(path).unwrap();
                } else {
                    let mut results = committed_results(
                        if case == "failed" { "failed" } else { "passed" },
                        input_record(&head, "clean"),
                    );
                    results["runId"] = json!("test-pending");
                    results["input"]["eligible"] = json!(case == "unacknowledged");
                    fs::write(path, results.to_string()).unwrap();
                }
            }));
        });
        let decision = decide(&state, &parent);
        assert_eq!(sighting_reads(&transport), 0);
        outcomes.push((case, decision, Err(expected)));
    }
    // Execute every interleaving before reporting a mismatch.
    for (case, actual, expected) in &outcomes {
        eprintln!("pending transition {case}: {actual:?}");
        assert_eq!(actual, expected, "{case}; all outcomes: {outcomes:?}");
    }
}

#[test]
fn a_running_result_before_input_capture_does_not_supersede_a_terminal_pass() {
    let (state, parent, root, head, older) = passed_baseline();
    let transport = install_sighting_transport(&state, &root, 1, present_sighting());
    let mut running = pending_results("test-before-input", &head);
    running.as_object_mut().unwrap().remove("input");
    // The launcher's initial file lists planned stages as unrun before it
    // registers, then captures and writes input.
    running["stages"] = json!([{ "name": "rust-tests", "state": "unrun" }]);
    let newer = register_newer(&state, &parent, &root, running.clone());
    assert_eq!(
        decide(&state, &parent),
        Ok(AcceptanceCommittedInputDecision::Admitted(
            AcceptanceCommittedInputAdmission {
                recorded_source: None,
                run_id: older.run_id,
                commit: head
            }
        ))
    );
    for invalid in [Value::Null, json!({"kind":"commit", "cleanBefore":"bad"})] {
        running["input"] = invalid;
        fs::write(
            PathBuf::from(&newer.run_directory).join("results.json"),
            running.to_string(),
        )
        .unwrap();
        assert!(
            matches!(
                decide(&state, &parent),
                Err(AcceptanceCommittedInputRefusal::ScanIncomplete(
                    AcceptanceCommittedInputScanIncomplete::UnreadableOrIncoherentResults {
                        ref run_id,
                        scanned: 1,
                        total: 2,
                        ..
                    }
                )) if run_id == &newer.run_id
            ),
            "a present but incoherent input is never the initial pending window"
        );
    }
    assert_eq!(sighting_reads(&transport), 0);
}

pub(super) fn retain_registration(state: &AppState, newer: &TestRunRegistration) {
    state.refresh_test_runs();
    {
        let mut inner = state.inner.lock().unwrap();
        let entry = inner
            .test_runs
            .find(&newer.run_id)
            .expect("the artifact is indexed");
        // As the compactor does, copy the current host row, including its
        // acknowledgement; a pre-ack caller snapshot is not the survivor.
        let mut retained = inner.test_run_registrations[&newer.run_id].clone();
        assert_eq!(retained.verification_record, newer.verification_record);
        retained.stage_names.clear();
        let row = TestRunCompacted {
            compacted: true,
            request_identity: entry.disk.request_identity.clone(),
            request_stamp: entry.disk.request_stamp,
            results_stamp: entry.disk.results_stamp,
            summary: test_run_minimal_summary(entry.summary.clone()),
            registration: Some(retained),
            observations: Vec::new(),
            reason: "reader fixture of installed retained history".to_owned(),
            artifact_conflict: false,
            artifact_unavailable: false,
        };
        // Model the installed compaction snapshot, not the eligibility/cap
        // algorithm: the real compactor retains this row and its artifacts.
        inner.test_run_registrations.remove(&newer.run_id);
        inner.test_runs.registered.remove(&newer.run_id);
        inner
            .test_runs
            .entries
            .retain(|entry| entry.summary.run_id != newer.run_id);
        inner
            .test_runs
            .compactions_durable
            .insert(newer.run_id.clone());
        inner
            .test_run_compacted
            .insert(newer.run_id.clone(), row.clone());
        assert!(test_run_compact_is_installed(&*inner, &row));
    }
}

#[test]
fn a_compacted_newer_failure_still_supersedes_an_older_pass() {
    let (state, parent, root, head, older) = passed_baseline();
    let task = task_under(current_claim(1, older.work_binding.clone()));
    let deadline = || std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD;
    assert_eq!(
        decide_task(&state, &parent, &task, deadline()),
        Ok(AcceptanceCommittedInputDecision::Admitted(
            AcceptanceCommittedInputAdmission {
                recorded_source: None,
                run_id: older.run_id,
                commit: head.clone(),
            }
        )),
        "the supplied live work-run binding admits before a newer run exists"
    );
    let transport = install_sighting_transport(&state, &root, 1, present_sighting());
    let mut results = committed_results("failed", input_record(&head, "clean"));
    results["runId"] = json!("test-compacted-failure");
    results["input"]["eligible"] = json!(false);
    let newer = register_newer(&state, &parent, &root, results);
    assert_eq!(
        decide(&state, &parent),
        Err(AcceptanceCommittedInputRefusal::NoEligibleRun {
            commit: head.clone()
        }),
        "the active newer failure already refuses"
    );
    retain_registration(&state, &newer);
    assert!(
        PathBuf::from(&newer.run_directory)
            .join("results.json")
            .is_file()
    );
    assert_eq!(
        decide(&state, &parent),
        Err(AcceptanceCommittedInputRefusal::NoEligibleRun {
            commit: head.clone()
        }),
        "retention must not hide the newer failure"
    );
    let path = PathBuf::from(&newer.run_directory).join("results.json");
    fs::remove_file(path).unwrap();
    assert_eq!(
        decide(&state, &parent),
        Err(AcceptanceCommittedInputRefusal::ScanIncomplete(
            AcceptanceCommittedInputScanIncomplete::UnreadableOrIncoherentResults {
                run_id: newer.run_id.clone(),
                detail: "results.json is missing, unreadable, malformed, or oversized",
                scanned: 1,
                total: 2,
            }
        )),
        "an unreadable retained newer result cannot fall back to the older PASS"
    );
    state
        .inner
        .lock()
        .unwrap()
        .test_run_compacted
        .update(&newer.run_id, |row| {
            row.registration
                .as_mut()
                .unwrap()
                .work_binding
                .as_mut()
                .unwrap()
                .run_id = "another-work-run".to_owned();
        })
        .unwrap();
    assert_eq!(
        decide_task(&state, &parent, &task, deadline()),
        Ok(AcceptanceCommittedInputDecision::Admitted(
            AcceptanceCommittedInputAdmission {
                recorded_source: None,
                run_id: COMMITTED_RUN_ID.to_owned(),
                commit: head
            }
        )),
        "the live binding excludes retained rows of another work run"
    );
    assert_eq!(sighting_reads(&transport), 0);
}

#[test]
fn an_acknowledged_pass_survives_installed_compaction_before_or_during_the_read() {
    for during in [false, true] {
        let (state, parent, root, head, registration) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        if during {
            let state = state.clone();
            let registration = registration.clone();
            TEST_ACCEPTANCE_COMMITTED_INPUT_BEFORE_RECHECK.with(|slot| {
                *slot.borrow_mut() =
                    Some(Box::new(move || retain_registration(&state, &registration)));
            });
        } else {
            retain_registration(&state, &registration);
        }
        assert_eq!(
            decide(&state, &parent),
            Ok(AcceptanceCommittedInputDecision::Admitted(
                AcceptanceCommittedInputAdmission {
                    recorded_source: None,
                    run_id: registration.run_id.clone(),
                    commit: head
                }
            )),
            "during={during}: the retained original binding and receipt still decide"
        );
        state
            .inner
            .lock()
            .unwrap()
            .test_run_compacted
            .remove(&registration.run_id);
        assert_eq!(
            decide(&state, &parent),
            Ok(AcceptanceCommittedInputDecision::Legacy),
            "during={during}: absent retained registration supplies no authority"
        );
        assert_eq!(sighting_reads(&transport), 0);
    }
}

// Matching registration clones have independent coherent result files, so
// Unknown cannot mask the reader's bounded-scan decision.
fn add_scan_rows(
    state: &AppState,
    prototype: &TestRunRegistration,
    head: &str,
    count: usize,
    started: bool,
) {
    for index in 0..count {
        let mut row = prototype.clone();
        row.run_id = format!("test-scan-{index:02}");
        row.run_directory = PathBuf::from(&prototype.run_directory)
            .with_file_name(&row.run_id)
            .to_string_lossy()
            .into_owned();
        row.registered_at = format!("2026-10-30T09:59:59.{index:03}Z");
        row.verification_record = None;
        let mut results = if started {
            committed_results("failed", input_record(&"f".repeat(40), "clean"))
        } else {
            never_started_results("refused dirty before the run", head)
        };
        results["runId"] = json!(row.run_id);
        fs::create_dir_all(&row.run_directory).unwrap();
        fs::write(
            PathBuf::from(&row.run_directory).join("results.json"),
            results.to_string(),
        )
        .unwrap();
        let mut inner = state.inner.lock().unwrap();
        inner.test_runs.registered.insert(row.run_id.clone());
        inner.test_run_registrations.insert(row.run_id.clone(), row);
    }
}

struct SelectionLimitGuard(Option<usize>);

impl SelectionLimitGuard {
    fn set(limit: usize) -> Self {
        let previous =
            TEST_ACCEPTANCE_COMMITTED_INPUT_SELECTION_MAX.with(|slot| slot.replace(Some(limit)));
        Self(previous)
    }
}

impl Drop for SelectionLimitGuard {
    fn drop(&mut self) {
        let previous = self.0;
        TEST_ACCEPTANCE_COMMITTED_INPUT_SELECTION_MAX.with(|slot| slot.set(previous));
    }
}

#[test]
fn a_truncated_scan_with_started_nonmatching_runs_is_incomplete() {
    let (state, parent, root, head, older) = passed_baseline();
    let transport = install_sighting_transport(&state, &root, 1, present_sighting());
    add_scan_rows(
        &state,
        &older,
        &head,
        ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX,
        true,
    );
    let _limit = SelectionLimitGuard::set(ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX);
    take_results_reads();
    let refusal = decide(&state, &parent).unwrap_err();
    assert_eq!(
        refusal,
        AcceptanceCommittedInputRefusal::ScanIncomplete(
            AcceptanceCommittedInputScanIncomplete::CandidateLimitReached {
                scanned: ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX,
                total: ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX + 1,
                commit: Some(head.clone()),
            }
        )
    );
    let api_error = refusal.into_api_error("w-task");
    assert!(
        api_error
            .message
            .starts_with("committed_input_scan_incomplete:")
    );
    assert!(
        api_error.message.contains("32 of 33")
            && api_error
                .message
                .contains("1 older candidate record(s) still need inspection")
            && api_error.message.contains(&head)
            && api_error
                .message
                .contains("without deleting historical run directories"),
        "{}",
        api_error.message
    );
    // 1 start read on the newest run + 1 outcome read per inspected candidate.
    assert_eq!(
        take_results_reads(),
        ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX + 1
    );
    assert_eq!(sighting_reads(&transport), 0);
}

#[test]
fn long_claim_selects_qualifying_settled_record_beyond_the_legacy_per_request_bound() {
    // 1. Qualifying settled PASS is newest with an older registration behind it:
    //    only the deciding newest candidate is read; older history is never opened.
    {
        let (state, parent, root, head, newest) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        let mut older = newest.clone();
        older.run_id = "test-older-history-unopened".to_owned();
        older.run_directory = PathBuf::from(&newest.run_directory)
            .with_file_name(&older.run_id)
            .to_string_lossy()
            .into_owned();
        older.registered_at = "2026-10-30T09:59:57.000Z".to_owned();
        older.verification_record = None;
        {
            let mut inner = state.inner.lock().unwrap();
            inner.test_runs.registered.insert(older.run_id.clone());
            inner
                .test_run_registrations
                .insert(older.run_id.clone(), older);
        }
        take_results_reads();
        assert_eq!(
            decide(&state, &parent),
            Ok(AcceptanceCommittedInputDecision::Admitted(
                AcceptanceCommittedInputAdmission {
                    recorded_source: None,
                    run_id: newest.run_id.clone(),
                    commit: head.clone(),
                }
            ))
        );
        // 1 start read + 1 selection read on the deciding newest run; the older
        // registration (without results.json) is never opened.
        assert_eq!(take_results_reads(), 2);
        assert!(matches!(
            request(&state, &parent).unwrap_or_else(|error| panic!("{}", error.message)),
            AcceptanceEvaluationRequestResponse::Spawned { .. }
        ));
        assert_eq!(sighting_reads(&transport), 0);
    }

    // 2. Qualifying settled PASS sits behind 32 newer non-matching started runs
    //    (minimal crossing: 33 total, beyond the legacy 32-run cap covered by
    //    a_truncated_scan_with_started_nonmatching_runs_is_incomplete).
    {
        let (state, parent, root, head, older) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        let newer_count = ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX;
        add_scan_rows(&state, &older, &head, newer_count, true);
        take_results_reads();
        assert_eq!(
            decide(&state, &parent),
            Ok(AcceptanceCommittedInputDecision::Admitted(
                AcceptanceCommittedInputAdmission {
                    recorded_source: None,
                    run_id: older.run_id.clone(),
                    commit: head.clone(),
                }
            ))
        );
        // 1 start read on newest + 1 outcome read for each of the 33 candidates.
        assert_eq!(take_results_reads(), newer_count + 2);
        assert!(matches!(
            request(&state, &parent).unwrap_or_else(|error| panic!("{}", error.message)),
            AcceptanceEvaluationRequestResponse::Spawned { .. }
        ));
        assert_eq!(sighting_reads(&transport), 0);
    }

    // 3. Qualifying settled PASS sits behind 32 newer coherent never-started runs
    //    (33 total): host registration metadata identifies the acknowledged
    //    candidate so the start scan advances past 32 and admits it.
    {
        let (state, parent, root, head, older) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        let newer_count = ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX;
        add_scan_rows(&state, &older, &head, newer_count, false);
        take_results_reads();
        assert_eq!(
            decide(&state, &parent),
            Ok(AcceptanceCommittedInputDecision::Admitted(
                AcceptanceCommittedInputAdmission {
                    recorded_source: None,
                    run_id: older.run_id,
                    commit: head,
                }
            ))
        );
        // Reads each never-started run once, plus start+selection on older.
        assert_eq!(take_results_reads(), newer_count + 2);
        assert_eq!(sighting_reads(&transport), 0);
    }

    // 4. Long-lived claim with >32 runs (33) all on other commits and none on
    //    HEAD reports NoEligibleRun rather than ScanIncomplete.
    {
        let (state, parent, root, head, prototype) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        {
            let mut inner = state.inner.lock().unwrap();
            inner.test_run_registrations.remove(&prototype.run_id);
            inner.test_runs.registered.remove(&prototype.run_id);
        }
        let other_commit_count = ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX + 1;
        add_scan_rows(&state, &prototype, &head, other_commit_count, true);
        take_results_reads();
        assert_eq!(
            decide(&state, &parent),
            Err(AcceptanceCommittedInputRefusal::NoEligibleRun {
                commit: head.clone()
            })
        );
        assert_eq!(take_results_reads(), other_commit_count + 1);
        assert_eq!(sighting_reads(&transport), 0);
    }
}

#[test]
fn long_claim_refuses_newer_missing_incoherent_pending_or_failed_evidence_beyond_32() {
    // Minimal crossing: 33 newer runs + 1 older settled PASS = 34 total.
    // Index 0 is the 33rd newest run (beyond 32, still newer than the older PASS).
    let newer_count = ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX + 1;
    let damaged_index = 0;

    for case in [
        "missing newer results",
        "incoherent newer input",
        "newer failure on HEAD",
        "newer unacknowledged pass on HEAD",
    ] {
        let (state, parent, root, head, older) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        add_scan_rows(&state, &older, &head, newer_count, true);
        let target_id = format!("test-scan-{damaged_index:02}");
        let target_dir = PathBuf::from(
            &state.inner.lock().unwrap().test_run_registrations[&target_id].run_directory,
        );
        let results_path = target_dir.join("results.json");
        match case {
            "missing newer results" => fs::remove_file(&results_path).unwrap(),
            "incoherent newer input" => {
                let mut input = input_record(&head, "clean");
                input["after"]["commit"] = json!("a".repeat(40));
                let mut results = committed_results("passed", input);
                results["runId"] = json!(target_id);
                fs::write(&results_path, results.to_string()).unwrap();
            }
            "newer failure on HEAD" => {
                let mut results = committed_results("failed", input_record(&head, "clean"));
                results["runId"] = json!(target_id);
                fs::write(&results_path, results.to_string()).unwrap();
            }
            "newer unacknowledged pass on HEAD" => {
                let mut results = committed_results("passed", input_record(&head, "clean"));
                results["runId"] = json!(target_id);
                fs::write(&results_path, results.to_string()).unwrap();
            }
            _ => unreachable!(),
        }
        let result = decide(&state, &parent);
        assert_eq!(sighting_reads(&transport), 0, "{case}");
        match case {
            "missing newer results" | "incoherent newer input" => {
                let refusal = result.unwrap_err();
                assert!(
                    matches!(
                        &refusal,
                        AcceptanceCommittedInputRefusal::ScanIncomplete(
                            AcceptanceCommittedInputScanIncomplete::UnreadableOrIncoherentResults {
                                run_id,
                                scanned: 33,
                                total: 34,
                                ..
                            }
                        ) if run_id == &target_id
                    ),
                    "{case}: {refusal:?}"
                );
                let error = refusal.into_api_error("w-task");
                assert!(
                    error
                        .message
                        .starts_with("committed_input_scan_incomplete:")
                        && error.message.contains(&target_id)
                        && error.message.contains("inspected 33 of 34")
                        && error
                            .message
                            .contains("1 older candidate record(s) remain uninspected behind it")
                        && error
                            .message
                            .contains("without deleting historical run directories"),
                    "{case}: {}",
                    error.message
                );
            }
            "newer failure on HEAD" => {
                assert_eq!(
                    result,
                    Err(AcceptanceCommittedInputRefusal::NoEligibleRun {
                        commit: head.clone()
                    }),
                    "{case}"
                );
            }
            "newer unacknowledged pass on HEAD" => {
                assert!(
                    matches!(
                        result,
                        Err(AcceptanceCommittedInputRefusal::RecordNotAcknowledged {
                            ref run_id,
                            ref commit,
                            ..
                        }) if run_id == &target_id && commit == &head
                    ),
                    "{case}: {result:?}"
                );
            }
            _ => unreachable!(),
        }
    }

    // Pending-only run blocks legacy fallback with exact condition and recovery step.
    {
        let (state, parent, root, head, prototype) = passed_baseline();
        let transport = install_sighting_transport(&state, &root, 1, present_sighting());
        {
            let mut inner = state.inner.lock().unwrap();
            inner.test_run_registrations.remove(&prototype.run_id);
            inner.test_runs.registered.remove(&prototype.run_id);
        }
        let pending = register_newer(
            &state,
            &parent,
            &root,
            pending_results("test-only-pending", &head),
        );
        let refusal = decide(&state, &parent).unwrap_err();
        assert_eq!(
            refusal,
            AcceptanceCommittedInputRefusal::ScanIncomplete(
                AcceptanceCommittedInputScanIncomplete::PendingRunBlocksFlow {
                    run_id: pending.run_id.clone(),
                    scanned: 1,
                    total: 1,
                }
            )
        );
        let error = refusal.into_api_error("w-task");
        assert!(
            error
                .message
                .starts_with("committed_input_scan_incomplete:")
                && error.message.contains(&pending.run_id)
                && error.message.contains("still unfinished")
                && error
                    .message
                    .contains("no older candidate records need inspection before it finishes")
                && error
                    .message
                    .contains("without deleting historical run directories"),
            "{}",
            error.message
        );
        assert_eq!(sighting_reads(&transport), 0);
    }
}

#[test]
fn deadline_expiry_on_final_start_read_reports_deadline_exceeded_not_legacy_or_cap() {
    let (state, parent, root, head, prototype) = passed_baseline();
    let transport = install_sighting_transport(&state, &root, 1, present_sighting());
    {
        let mut inner = state.inner.lock().unwrap();
        inner.test_run_registrations.remove(&prototype.run_id);
        inner.test_runs.registered.remove(&prototype.run_id);
    }
    add_scan_rows(&state, &prototype, &head, 1, false);
    let (target, named_root) = {
        let inner = state.inner.lock().unwrap();
        (
            acceptance_evaluation_host_target_locked(&inner, &parent).unwrap(),
            AcceptanceEvaluationSourceRoot::from_entry(&inner.engram_work_source_roots[0]),
        )
    };
    let task = task_under(current_claim(1, prototype.work_binding));
    let before = std::time::Instant::now();
    let deadline = before + Duration::from_secs(60);
    take_results_reads();
    let expired = state.acceptance_committed_input_decision(
        &parent,
        &target.connection,
        &target.store,
        &task,
        Some(&named_root),
        deadline,
        &|| {
            if TEST_ACCEPTANCE_COMMITTED_INPUT_RESULTS_READS.with(|reads| reads.get() >= 1) {
                deadline
            } else {
                before
            }
        },
    );
    assert_eq!(
        expired,
        Err(AcceptanceCommittedInputRefusal::ScanIncomplete(
            AcceptanceCommittedInputScanIncomplete::DeadlineExceeded {
                phase: "candidate start scan",
                candidates: Some((1, 1)),
            }
        ))
    );
    assert_eq!(take_results_reads(), 1);
    assert_eq!(sighting_reads(&transport), 0);
}

#[test]
fn scan_incomplete_refusal_messages_disclose_condition_remaining_records_and_recovery() {
    let cases = [
        (
            AcceptanceCommittedInputScanIncomplete::CandidateLimitReached {
                scanned: 32,
                total: 87,
                commit: Some("a".repeat(40)),
            },
            &[
                "32 of 87",
                "55 older candidate record(s) still need inspection",
                "without deleting historical run directories",
            ][..],
        ),
        (
            AcceptanceCommittedInputScanIncomplete::CandidateLimitReached {
                scanned: 32,
                total: 33,
                commit: None,
            },
            &[
                "32 of 33",
                "1 older candidate record(s) still need inspection",
                "cannot fall back to legacy",
                "without deleting historical run directories",
            ][..],
        ),
        (
            AcceptanceCommittedInputScanIncomplete::DeadlineExceeded {
                phase: "candidate outcome selection",
                candidates: Some((10, 45)),
            },
            &[
                "candidate outcome selection",
                "10 of 45",
                "35 older candidate record(s) still need inspection",
                "without deleting historical run directories",
            ][..],
        ),
        (
            AcceptanceCommittedInputScanIncomplete::DeadlineExceeded {
                phase: "disposition check",
                candidates: None,
            },
            &[
                "disposition check",
                "candidate inspection did not run before the deadline",
                "without deleting historical run directories",
            ][..],
        ),
        (
            AcceptanceCommittedInputScanIncomplete::DeadlineExceeded {
                phase: "source recheck",
                candidates: Some((0, 0)),
            },
            &[
                "source recheck",
                "no additional candidate records need inspection",
                "without deleting historical run directories",
            ][..],
        ),
        (
            AcceptanceCommittedInputScanIncomplete::UnreadableOrIncoherentResults {
                run_id: "test-bad-1".to_owned(),
                detail: "results.json is missing, unreadable, malformed, or oversized",
                scanned: 3,
                total: 3,
            },
            &[
                "test-bad-1",
                "inspected 3 of 3",
                "no older candidate records remain uninspected",
                "without deleting historical run directories",
            ][..],
        ),
        (
            AcceptanceCommittedInputScanIncomplete::SourceFormatChanged,
            &[
                "source-id format",
                "no additional candidate records need inspection",
                "without deleting historical run directories",
            ][..],
        ),
    ];
    for (reason, expected_substrings) in cases {
        let error = AcceptanceCommittedInputRefusal::ScanIncomplete(reason.clone())
            .into_api_error("w-task");
        assert!(
            error
                .message
                .starts_with("committed_input_scan_incomplete:"),
            "{reason:?}: {}",
            error.message
        );
        for needle in expected_substrings {
            assert!(
                error.message.contains(needle),
                "{reason:?}: missing `{needle}` in `{}`",
                error.message
            );
        }
    }
}

#[test]
fn exactly_the_bound_of_coherent_never_started_runs_allows_legacy() {
    let (state, parent, root, head, prototype) = passed_baseline();
    let transport = install_sighting_transport(&state, &root, 1, present_sighting());
    state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .remove(&prototype.run_id);
    add_scan_rows(
        &state,
        &prototype,
        &head,
        ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX,
        false,
    );
    take_results_reads();
    assert_eq!(
        decide(&state, &parent),
        Ok(AcceptanceCommittedInputDecision::Legacy)
    );
    assert_eq!(
        take_results_reads(),
        ACCEPTANCE_COMMITTED_INPUT_CANDIDATES_MAX
    );
    assert_eq!(sighting_reads(&transport), 0);
}
