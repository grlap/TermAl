use super::*;

#[test]
fn detached_cargo_settles_only_the_registered_worker_result() {
    for (option, disk_input, disk_detached, matching_args, worker_exit, associated) in [
        ("--input commit", "commit", true, true, 0, true),
        ("", "commit", true, true, 101, true),
        ("", "plain", true, true, 0, false),
        ("--input plain", "plain", true, true, 0, false),
        ("--input commit", "commit", false, true, 0, false),
        ("--input commit", "commit", true, false, 0, false),
        ("--detach", "commit", true, true, 0, false),
    ] {
        let outcome = if worker_exit == 0 { "passed" } else { "failed" };
        let fixture = RunFixture::new("detached-focused-settlement");
        let (session, _) = engram_session(&fixture, false);
        let (runtime, _rx) = test_codex_runtime_handle("detached-focused");
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
            inner.sessions[index].engram.work_binding = Some(binding());
        }
        let provenance = EngramObservationProvenance::Ambient;
        let key = "original-provider-command";
        // The displayed command is capped at 512 bytes. The last character
        // of a real test selector still belongs to the worker request.
        let prefix = "a".repeat(600);
        let command = format!(
            "node scripts/test-launcher.mjs focused {option} --detach --notify coordinator -- cargo test --lib {prefix}x"
        );
        let command = command.as_str();
        assert!(engram_check_command(command).is_none());
        fixture.state.note_engram_command_started(
            &session,
            &provenance,
            key,
            Some(command),
            Some(&test_run_display_path(&fixture.root)),
        );

        let selector = format!("{prefix}{}", if matching_args { 'x' } else { 'y' });
        let argv = ["cargo", "test", "--lib", selector.as_str()];
        let started = test_run_timestamp();
        let mut request = commit_request(&fixture.root);
        request["owner"] = json!(session);
        request["started"] = json!(started);
        request["full"] = json!(false);
        request["input"] = json!(disk_input);
        request["detached"] = json!(disk_detached);
        request["stages"] = json!([{"name":"focused","command":"cargo","args": &argv[1..]}]);
        let mut results = commit_results();
        results["state"] = json!(outcome);
        results["exitCode"] = json!(worker_exit);
        results["started"] = json!(started);
        results["ended"] = json!(test_run_timestamp());
        let mut worker = stage("focused", outcome, worker_exit, &argv, 0);
        worker["started"] = results["started"].clone();
        worker["ended"] = results["ended"].clone();
        worker["tests"] = json!({"runner":"cargo-libtest","passed":20,"failed":i32::from(worker_exit != 0),"ignored":0});
        results["stages"] = json!([worker]);
        results["input"]["eligible"] = json!(worker_exit == 0);
        let mut run = record_run(
            &fixture,
            &format!("test-{}", Uuid::new_v4()),
            request,
            results,
        );
        initiated_by(&mut run, &session);
        run.registration.started_at = Some(started.clone());
        run.registration.registered_at = started;
        run.registration.detached = Some(disk_detached);
        run.registration.preset = TestRunPreset::Focused;
        run.registration.stage_names = vec!["focused".to_owned()];
        register(&fixture, &[&run]);

        let directory = test_run_display_path(&run.run_dir);
        fixture.state.note_engram_command_finished(
            &session,
            &provenance,
            key,
            command,
            &format!("RUN {directory}\nCANCEL_KEY fixture\nDetached focused launch. See the run summary.\nSTARTED {directory}\npid=42 completion=mailbox:coordinator"),
            Some(EngramCommandExit::Code(0)),
        );
        let execution = {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                inner
                    .test_run_observations
                    .values()
                    .all(|row| row.evidence.is_empty())
            );
            inner
                .test_run_observations
                .values()
                .find(|row| engram_verification_record_row_matches(row, &run.registration))
                .map(|row| row.execution_id.clone())
        };
        assert_eq!(
            execution.is_some(),
            associated,
            "{option}, disk={disk_input}/{disk_detached}, args={matching_args}"
        );
        if disk_input == "plain" {
            continue;
        }
        let frozen = ready(&run.registration);
        assert_eq!(frozen.record["checks"][0]["outcome"], outcome);
        let receipt: EngramVerificationRecordReceipt = serde_json::from_value(json!({
            "operation": PRODUCER, "producer": PRODUCER, "run_outcome": outcome,
            "verifications": [{"stage":"focused", "record_id":record_id(0)}],
        }))
        .unwrap();
        let settle = || {
            fixture.state.complete_engram_verification_record(
                &run.registration,
                &frozen.body,
                &receipt,
            )
        };
        if let Some(execution) = execution {
            assert_eq!(settle(), EngramVerificationRecordSettlement::Settled);
            settle();
            assert_eq!(row_records(&fixture, &execution), [Some(record_id(0))]);
        } else {
            assert!(matches!(
                settle(),
                EngramVerificationRecordSettlement::Unassociated { .. }
            ));
        }
    }
}
