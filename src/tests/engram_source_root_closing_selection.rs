//! Deferred selection closes the predecessor durably before controlled dispatch.
//! Unsolicited adoption instead retains the original facts without certainty.
use super::*;

#[path = "engram_source_root_naming_races.rs"]
mod races;

#[path = "engram_source_root_terminal_selection.rs"]
mod terminal_selection;

#[path = "engram_source_root_selection_snapshot.rs"]
mod snapshot;

impl TwoClaims {
    fn stop_before_capture(&self, uncertain: bool) -> EngramRuntimeClosingJob {
        self.turn.begin("A owns this stopped turn.");
        self.check_first("only-A-check");
        self.name_other();
        let runtime = {
            let mut inner = self.turn.state.inner.lock().unwrap();
            let id = inner.next_message_id();
            let record = inner.session_mut(&self.turn.session_id).unwrap();
            record.engram.unadmitted_worker_running = true;
            if uncertain {
                record
                    .engram
                    .unadmitted_active_turn
                    .as_mut()
                    .unwrap()
                    .source_attribution_uncertain = true;
            }
            // Keep the fixture's channel runtime for the later real dispatch;
            // Stop sees the provider detached and still owns its terminal facts.
            let runtime = record.runtime.clone();
            record.runtime = SessionRuntime::None;
            queue_prompt_on_record(
                record,
                PendingPrompt {
                    attachments: Vec::new(),
                    id,
                    timestamp: stamp_now(),
                    text: "The first successor belongs to B.".into(),
                    expanded_text: None,
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
            );
            self.turn.state.commit_locked(&mut inner).unwrap();
            runtime
        };
        self.turn
            .state
            .stop_session_with_options(
                &self.turn.session_id,
                StopSessionOptions {
                    dispatch_queued_prompts_on_success: true,
                    pause_automatic_resumes_on_success: false,
                    orchestrator_stop_instance_id: None,
                },
            )
            .unwrap();
        self.turn.record_mut(|record| {
            assert!(record.engram.unadmitted_active_turn.is_none());
            assert_eq!(record.engram.work_binding.as_ref(), Some(&self.first));
            assert_eq!(
                record.queued_prompts.len(),
                1,
                "B cannot open before A capture is durable"
            );
            assert!(engram_named_selection_capture_pending(record));
            record.runtime = runtime;
            let job = record.engram.unadmitted_closing_jobs.last().unwrap();
            assert_eq!(job.scope.binding.as_ref(), Some(&self.first));
            assert_eq!(job.trace.opening_scope.as_ref(), Some(&job.scope));
            job.clone()
        })
    }

    fn release_worker(&self) {
        self.turn
            .record_mut(|record| record.engram.unadmitted_worker_running = false);
        self.turn
            .state
            .start_runtime_observation_worker(&self.turn.session_id);
    }

    fn wait_for_recorded_while_active(
        &self,
        job: &EngramRuntimeClosingJob,
        successor: &EngramRuntimeObservedTurn,
    ) {
        let guard = phase_sync::PollGuard::new();
        loop {
            let recorded = self.turn.record(|record| {
                assert_eq!(record.engram.work_binding.as_ref(), Some(&self.second));
                assert_eq!(
                    record.engram.unadmitted_active_turn.as_ref(),
                    Some(successor)
                );
                record
                    .engram
                    .unadmitted_reports
                    .iter()
                    .find(|report| report.host_turn_ref == job.trace.host_turn_ref)
                    .is_some_and(|report| {
                        !report.envelopes.is_empty()
                            && report.envelopes.iter().all(|envelope| {
                                matches!(
                                    envelope.delivery,
                                    EngramRuntimeObservationDelivery::Recorded { .. }
                                )
                            })
                    })
            });
            if recorded {
                break;
            }
            guard.wait("the exact A report is recorded without modifying active B");
        }
    }
}

#[test]
fn exact_named_predecessor_distinguishes_active_missing_and_terminal_custody() {
    let fixture = TwoClaims::new("named-predecessor-active-diagnostic");
    fixture.turn.begin("A still owns this turn.");
    fixture.name_other();
    let turn = fixture.turn.record(|record| {
        assert!(record.engram.unadmitted_reports.is_empty());
        assert!(record.engram.unadmitted_closing_jobs.is_empty());
        record
            .engram
            .unadmitted_active_turn
            .as_ref()
            .unwrap()
            .host_turn_ref
            .clone()
    });
    let inspect = |id: &str| {
        serde_json::to_value(
            runtime_predecessor_diagnostic(
                &fixture.turn.state,
                &fixture.turn.session_id,
                id,
                || panic!("there is no report to read back"),
            )
            .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(
        inspect(&turn),
        json!({"observation":"active_trace", "predecessorPending":true,
            "reportReadback":null, "reportDelivery":null})
    );
    fixture.turn.record(|record| {
        assert!(engram_named_selection_capture_pending(record));
        assert_eq!(
            record
                .engram
                .unadmitted_active_turn
                .as_ref()
                .unwrap()
                .host_turn_ref,
            turn
        );
    });
    fixture.turn.record_mut(|record| {
        record.engram.unadmitted_active_turn = None;
    });
    assert_eq!(
        inspect(&turn),
        json!({"observation":"unknown", "predecessorPending":false,
            "reportReadback":null, "reportDelivery":null})
    );

    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        assert!(settle_engram_named_predecessor_locked(
            &mut inner,
            index,
            Some("closing scope could not be captured"),
        ));
        let record = &inner.sessions[index];
        assert!(record.engram.unadmitted_reports.is_empty());
        assert!(record.engram.unadmitted_closing_jobs.is_empty());
    }
    assert_eq!(
        inspect(&turn),
        json!({"observation":"terminal_no_report", "predecessorPending":false,
            "reportReadback":null, "reportDelivery":null})
    );
    assert_eq!(
        inspect(&format!("runtime-turn-{}", Uuid::new_v4())),
        json!({"observation":"unknown", "predecessorPending":null,
            "reportReadback":null, "reportDelivery":null})
    );
}

fn assert_stop_capture_barrier(named: bool, uncertain: bool, label: &str) {
    let fixture = TwoClaims::with_named_root(label, named);
    let job = fixture.stop_before_capture(uncertain);
    if !named {
        assert_eq!(job.scope.root, EngramNamedRootState::None);
    }
    fixture.release_worker();
    let request = fixture.turn.observation_for(&job.trace.host_turn_ref);
    assert_eq!(request["binding"], json!(fixture.first));
    assert_eq!(
        request["occurrence"]["observed_checks"][0]["host_check_id"],
        json!(job.trace.commands[0].check.host_check_id)
    );
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &request);
    if uncertain {
        assert!(request["occurrence"]["source_change"].is_null());
    }
    let guard = phase_sync::PollGuard::new();
    let successor = loop {
        let opening = fixture
            .turn
            .record(|record| record.engram.unadmitted_active_turn.clone());
        if let Some(opening) = opening {
            break opening;
        }
        guard.wait("B opens only after A's exact report readback");
    };
    assert_ne!(successor.host_turn_ref, job.trace.host_turn_ref);
    assert_eq!(
        successor.opening_root.as_ref().unwrap().binding,
        fixture.second
    );
    let report = fixture.turn.record(|record| {
        assert!(record.engram.pending_naming_selection.is_none());
        record
            .engram
            .unadmitted_reports
            .iter()
            .find(|report| report.host_turn_ref == job.trace.host_turn_ref)
            .unwrap()
            .clone()
    });
    // Delivery may already advance the report's version. The committed B row
    // must retain the identical A intent, independently of receipt progress.
    let saved: PersistedSessionRecord = {
        let db = open_sqlite_state_read_connection(&fixture.turn.state.persistence_path).unwrap();
        let raw: String = db
            .query_row(
                "SELECT value_json FROM sessions WHERE id = ?1",
                [&fixture.turn.session_id],
                |row| row.get(0),
            )
            .unwrap();
        let mut parsed: PersistedSessionRecord = serde_json::from_str(&raw).unwrap();
        if parsed.engram_observation_storage_version.is_some() {
            let loaded = crate::persist::load_session_observations_for_session_in_tx(
                &db,
                &fixture.turn.session_id,
            )
            .unwrap();
            parsed.engram_unadmitted_reports = loaded
                .reports
                .into_iter()
                .map(|(_, report)| report)
                .collect();
        }
        parsed
    };
    assert_eq!(
        saved
            .engram_unadmitted_active_turn
            .as_ref()
            .unwrap()
            .host_turn_ref,
        successor.host_turn_ref
    );
    let saved_report = saved
        .engram_unadmitted_reports
        .iter()
        .find(|retained| retained.host_turn_ref == job.trace.host_turn_ref)
        .unwrap();
    assert_eq!(
        saved_report
            .envelopes
            .iter()
            .map(|e| &e.request)
            .collect::<Vec<_>>(),
        report
            .envelopes
            .iter()
            .map(|e| &e.request)
            .collect::<Vec<_>>()
    );
    fixture.check_in("only-B-check", &fixture.second_root);
    let successor = fixture
        .turn
        .record(|record| record.engram.unadmitted_active_turn.clone().unwrap());
    fixture.wait_for_recorded_while_active(&job, &successor);
    fixture
        .turn
        .transport
        .enable_named_roots(&fixture.turn.session_id, &fixture.second);
    let request = fixture.turn.finish();
    assert_eq!(request["binding"], json!(fixture.second));
    assert_eq!(
        request["occurrence"]["observed_checks"][0]["host_check_id"],
        json!(successor.commands[0].check.host_check_id)
    );
    assert_ne!(
        successor.commands[0].check.host_check_id,
        job.trace.commands[0].check.host_check_id
    );
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &request);
}

#[test]
fn stop_queued_successor_waits_for_the_named_predecessors_durable_capture() {
    assert_stop_capture_barrier(true, false, "stop-named-capture-barrier");
}

#[test]
fn prepared_named_predecessor_retries_delivery_while_successor_runs() {
    let fixture = TwoClaims::new("prepared-predecessor-store-repair");
    let job = fixture.stop_before_capture(false);
    let state = &fixture.turn.state;
    let session_id = &fixture.turn.session_id;
    state.shutdown_persist_blocking();

    let release = phase_sync::ReleaseGateOnDrop::new();
    let gate = release.gate();
    let (installed, deliveries) = mpsc::channel();
    let inner = Arc::downgrade(&state.inner);
    let session = session_id.to_owned();
    let turn_ref = job.trace.host_turn_ref.clone();
    let transport = fixture.turn.transport.clone();
    *state
        .runtime_observation_lifetime
        .install_hook
        .lock()
        .unwrap() = Some(Arc::new(move |phase| match phase {
        "closing_installed" => {
            let inner = inner.upgrade().unwrap();
            let inner = inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
            if record
                .engram
                .unadmitted_reports
                .iter()
                .any(|report| report.host_turn_ref == turn_ref)
            {
                transport
                    .observation_policy_errors
                    .lock()
                    .unwrap()
                    .push_back(EngramTransportError::remote(EngramControlErrorBody {
                        code: "projection_repair_required".to_owned(),
                        message: "private fixture repair detail".to_owned(),
                    }));
            }
        }
        "delivery_installed" => {
            let _ = installed.send(());
            phase_sync::wait_for_gate(&gate, true);
        }
        _ => {}
    }));
    fixture.release_worker();
    receive(&deliveries, "prepared predecessor waits for the store");

    let (waiting, successor) = fixture.turn.record(|record| {
        assert!(record.queued_prompts.is_empty());
        assert!(record.engram.pending_naming_selection.is_none());
        let successor = record.engram.unadmitted_active_turn.clone().unwrap();
        assert_eq!(
            successor.opening_root.as_ref().unwrap().binding,
            fixture.second
        );
        let report = record
            .engram
            .unadmitted_reports
            .iter()
            .find(|report| report.host_turn_ref == job.trace.host_turn_ref)
            .unwrap();
        assert_eq!(report.pending(), Some(0));
        assert!(report.store_wait_notice_posted);
        (report.clone(), successor)
    });
    assert!(
        runtime_observation_report_is_durable(&state.persistence_path, session_id, &waiting,)
            .unwrap()
    );
    let requests: Vec<_> = waiting
        .envelopes
        .iter()
        .map(|envelope| {
            assert_eq!(envelope.request["binding"], json!(fixture.first));
            envelope.request.clone()
        })
        .collect();
    assert_eq!(
        requests[0]["occurrence"]["observed_checks"][0]["host_check_id"],
        json!(job.trace.commands[0].check.host_check_id),
    );
    let sent = || {
        fixture
            .turn
            .transport
            .requests()
            .into_iter()
            .filter(|call| call.request["operation"] == "execution_observe")
            .map(|call| call.request)
            .collect::<Vec<_>>()
    };
    assert!(sent().is_empty());

    // The gate parks the real worker after its first retry install. Advance
    // the fixture's saved due time without waiting for the production delay.
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner.session_mut(session_id).unwrap();
        let updated = record.engram.unadmitted_reports.update_by_turn_ref(
            &job.trace.host_turn_ref,
            |report| {
                report.retry_at = "2000-01-01T00:00:00.000Z".to_owned();
                true
            },
        );
        assert!(updated);
        state.commit_session_locked(&mut inner, session_id).unwrap();
    }
    release.release();
    for _ in &requests {
        receive(&deliveries, "retained predecessor envelope is recorded");
    }
    fixture.turn.record(|record| {
        assert_eq!(
            record.engram.unadmitted_active_turn.as_ref(),
            Some(&successor)
        );
        let report = record
            .engram
            .unadmitted_reports
            .iter()
            .find(|report| report.host_turn_ref == job.trace.host_turn_ref)
            .unwrap();
        assert!(report.envelopes.iter().all(|envelope| matches!(
            envelope.delivery,
            EngramRuntimeObservationDelivery::Recorded { .. }
        )));
    });
    assert_eq!(sent(), requests);
}

#[test]
fn stop_queued_successor_preserves_the_unnamed_predecessors_workdir_scope() {
    assert_stop_capture_barrier(false, false, "stop-workdir-capture-barrier");
}

#[test]
fn uncertain_predecessor_is_recorded_unadmitted_before_the_queued_successor() {
    assert_stop_capture_barrier(true, true, "stop-uncertain-capture-barrier");
}

fn adopt_before_predecessor_capture(fixture: &TwoClaims) -> EngramRuntimeClosingJob {
    fixture.turn.begin("A runs before the unsolicited turn.");
    fixture.check_first("A-before-adopted");
    fixture.turn.record_mut(|record| {
        record.session.model = "model-at-naming".into();
    });
    fixture.name_other();
    fixture
        .turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    let token = fixture
        .turn
        .record(|record| record.runtime.runtime_token().unwrap());
    fixture.turn.end();
    let original = fixture.turn.record(|record| {
        record
            .engram
            .unadmitted_closing_jobs
            .last()
            .unwrap()
            .clone()
    });
    fixture
        .turn
        .state
        .open_unmediated_claude_turn(
            &fixture.turn.session_id,
            &token,
            ClaudeUnownedCause::NoPrompt,
        )
        .unwrap()
        .unwrap();
    fixture.turn.record(|record| {
        assert_eq!(record.engram.work_binding.as_ref(), Some(&fixture.second));
        assert_eq!(
            record
                .engram
                .unadmitted_active_turn
                .as_ref()
                .unwrap()
                .opening_root
                .as_ref()
                .unwrap()
                .binding,
            fixture.second
        );
        let job = record.engram.unadmitted_closing_jobs.last().unwrap();
        assert_eq!(job.trace.host_turn_ref, original.trace.host_turn_ref);
        assert_eq!(job.scope.binding, original.scope.binding);
        assert_eq!(job.trace.commands, original.trace.commands);
        assert!(job.trace.source_attribution_uncertain);
        assert_eq!(
            job.scope
                .historical_fields
                .get("adopted_successor_reason")
                .and_then(Value::as_str),
            Some(ENGRAM_ADOPTED_PREDECESSOR_REASON)
        );
        job.clone()
    })
}

#[test]
fn adopted_successor_opens_on_b_and_retains_a_uncertain_without_modifying_b() {
    let fixture = TwoClaims::new("adopted-before-predecessor-capture");
    let job = adopt_before_predecessor_capture(&fixture);
    fixture.check_in("B-after-adopted", &fixture.second_root);
    let successor = fixture
        .turn
        .record(|record| record.engram.unadmitted_active_turn.clone().unwrap());
    fixture.release_worker();
    let request = fixture.turn.observation_for(&job.trace.host_turn_ref);
    assert_eq!(request["binding"], json!(fixture.first));
    assert!(request["occurrence"]["source_change"].is_null());
    assert_eq!(
        request["occurrence"]["observed_checks"][0]["host_check_id"],
        json!(job.trace.commands[0].check.host_check_id)
    );
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &request);
    fixture.wait_for_recorded_while_active(&job, &successor);
    fixture.turn.record(|record| {
        assert!(record.session.messages.iter().any(|message| {
            matches!(message, Message::Text { text, .. }
                if text.contains(&job.trace.host_turn_ref)
                    && text.contains(ENGRAM_ADOPTED_PREDECESSOR_REASON))
        }))
    });
    fixture
        .turn
        .transport
        .enable_named_roots(&fixture.turn.session_id, &fixture.second);
    let request = fixture.turn.finish();
    assert_eq!(request["binding"], json!(fixture.second));
    assert_eq!(
        request["occurrence"]["observed_checks"][0]["host_check_id"],
        json!(successor.commands[0].check.host_check_id)
    );
}

fn assert_refused_adopted_predecessor(
    fixture: &TwoClaims,
    job: &EngramRuntimeClosingJob,
    expected_mismatch: Value,
) {
    let state = &fixture.turn.state;
    let session = &fixture.turn.session_id;
    let result = state.capture_runtime_observation_report(session, job);
    assert!(
        state
            .install_runtime_closing_result(session, job, result)
            .unwrap()
    );
    let diagnostic =
        runtime_predecessor_diagnostic(state, session, &job.trace.host_turn_ref, || {
            panic!("the refused predecessor did not create a report")
        })
        .unwrap();
    let diagnostic = serde_json::to_value(diagnostic).unwrap();
    assert_eq!(diagnostic["observation"], "terminal_no_report");
    assert_eq!(diagnostic["scopeMismatch"], expected_mismatch);
    fixture.turn.record(|record| {
        assert_eq!(record.engram.work_binding.as_ref(), Some(&fixture.second));
        assert!(
            record
                .engram
                .unadmitted_reports
                .iter()
                .all(|report| report.host_turn_ref != job.trace.host_turn_ref)
        );
    });
}

#[test]
fn refused_adopted_predecessor_reports_only_the_changed_root_generations() {
    let fixture = TwoClaims::new("adopted-predecessor-root-change");
    let job = adopt_before_predecessor_capture(&fixture);
    let pinned = {
        let mut roots = fixture.turn.transport.named_roots.lock().unwrap();
        let latest = roots
            .as_mut()
            .unwrap()
            .latest
            .get_mut(&fixture.first.claim_id)
            .unwrap();
        let generation = latest["generation"].as_i64().unwrap();
        latest["generation"] = json!(generation + 1);
        generation
    };
    assert_refused_adopted_predecessor(
        &fixture,
        &job,
        json!({
            "category":"root", "pinned":{"state":"bound","generation":pinned},
            "current":{"state":"bound","generation":pinned + 1}
        }),
    );
}

#[test]
fn refused_adopted_predecessor_reports_the_original_claims_changed_fence() {
    let label = "adopted-predecessor-fence-change";
    let fixture = TwoClaims::new(label);
    let job = adopt_before_predecessor_capture(&fixture);
    let mut held = naming_claim(label);
    let claim = &mut held.items[0];
    let pinned = fixture.first.claim_fence;
    claim.claim_fence = pinned + 1;
    claim.control_binding.as_mut().unwrap().claim_fence = claim.claim_fence;
    fixture.turn.transport.replace_held_claims([Ok(held)]);
    assert_refused_adopted_predecessor(
        &fixture,
        &job,
        json!({
            "category":"claim_fence", "pinned":pinned, "current":pinned + 1
        }),
    );
}

#[test]
fn refused_adopted_predecessor_with_a_missing_claim_reports_only_the_category() {
    let fixture = TwoClaims::new("adopted-predecessor-missing-claim");
    let job = adopt_before_predecessor_capture(&fixture);
    fixture
        .turn
        .transport
        .replace_held_claims([Ok(EngramHeldClaims {
            items: vec![],
            omitted: 0,
        })]);
    assert_refused_adopted_predecessor(&fixture, &job, json!({"category":"claim"}));
}

#[test]
fn restored_generation_collision_never_selects_an_unrelated_closing_job() {
    let fixture = TwoClaims::new("restored-naming-generation-collision");
    fixture.turn.begin("Old generation one A.");
    let runtime = fixture.turn.record(|record| record.runtime.clone());
    fixture.check_first("old-A-check");
    fixture
        .turn
        .record_mut(|record| record.engram.unadmitted_worker_running = true);
    fixture.turn.end();
    let restored = load_state(&fixture.turn.state.persistence_path)
        .unwrap()
        .unwrap();
    let mut record = restored.sessions[restored
        .find_session_index(&fixture.turn.session_id)
        .unwrap()]
    .clone();
    assert_eq!(record.active_turn_generation, 0);
    let old = record
        .engram
        .unadmitted_closing_jobs
        .last()
        .unwrap()
        .clone();
    assert_eq!(old.trace.generation, 1);
    assert!(old.trace.opening_scope.is_none());
    record.runtime = runtime;
    record.engram.work_binding = Some(fixture.first.clone());
    record.engram.named_root = Some(old.scope.root.clone());
    record.engram.unadmitted_worker_running = true;
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        inner.sessions[index] = record;
    }
    fixture.turn.begin("New generation one A after restore.");
    assert_eq!(
        fixture.turn.record(|record| record.active_turn_generation),
        old.trace.generation
    );
    fixture.name_other();
    fixture.turn.end();
    let token = fixture
        .turn
        .record(|record| record.runtime.runtime_token().unwrap());
    fixture
        .turn
        .state
        .open_unmediated_claude_turn(
            &fixture.turn.session_id,
            &token,
            ClaudeUnownedCause::NoPrompt,
        )
        .unwrap()
        .unwrap();
    fixture.turn.record_mut(|record| {
        let retained = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .find(|job| job.trace.host_turn_ref == old.trace.host_turn_ref)
            .unwrap();
        assert_eq!(
            retained, &old,
            "the restored job never inherits the new turn's transition"
        );
        let current = record
            .engram
            .unadmitted_closing_jobs
            .iter()
            .find(|job| job.trace.host_turn_ref != old.trace.host_turn_ref)
            .unwrap();
        assert!(current.trace.source_attribution_uncertain);
        assert_ne!(current.trace.host_turn_ref, old.trace.host_turn_ref);
        record.engram.unadmitted_closing_jobs.clear();
        record.engram.unadmitted_worker_running = false;
    });
}
