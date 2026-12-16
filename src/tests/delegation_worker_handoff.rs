//! Worker result metadata, ordinary Git locators and reported-test provenance.
//! Does not own worker admission, automatic integration or verification minting.
//! Reuses the slice-one Worker fixture; no live provider editing is claimed.

use super::delegation_support::install_delegation_codex_runtime;
use super::delegation_worker::WorkerFixture;
use super::*;

async fn start_worker() -> (WorkerFixture, String, String, String) {
    let fixture = WorkerFixture::new();
    let (status, body) = fixture.spawn("worker", fixture.isolated_policy(None)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let delegation = body["delegation"]["id"]
        .as_str()
        .expect("delegation")
        .to_owned();
    let child = body["childSession"]["id"]
        .as_str()
        .expect("child")
        .to_owned();
    let base = body["delegation"]["baseRevision"]
        .as_str()
        .expect("base")
        .to_owned();
    let command =
        recv_within_guard(&fixture.input_rx, "worker handoff prompt").expect("worker prompt");
    assert!(matches!(command, CodexRuntimeCommand::Prompt { .. }));
    (fixture, delegation, child, base)
}

fn push_child_message(fixture: &WorkerFixture, child: &str, message: Message) {
    let saved = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        match inner.find_session_index(child) {
            Some(index) => match inner.session_mut_by_index(index) {
                Some(record) => {
                    push_message_on_record(record, message);
                    fixture
                        .state
                        .commit_locked(&mut inner)
                        .map_err(|error| error.to_string())
                }
                None => Err("missing fixture child record".to_owned()),
            },
            None => Err("missing fixture child".to_owned()),
        }
    };
    saved.expect("child message persisted without an assertion under StateInner");
}

fn child_text(fixture: &WorkerFixture, child: &str, author: Author, text: &str) {
    let id = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        inner.next_message_id()
    };
    push_child_message(
        fixture,
        child,
        Message::Text {
            id,
            timestamp: stamp_now(),
            author,
            text: text.to_owned(),
            expanded_text: None,
            attachments: Vec::new(),
            source: None,
        },
    );
}

fn child_command(fixture: &WorkerFixture, child: &str, command: &str) {
    let id = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        inner.next_message_id()
    };
    push_child_message(
        fixture,
        child,
        Message::Command {
            id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            command: command.to_owned(),
            command_language: Some("shell".to_owned()),
            output: "transcript status alone is not a native test result".to_owned(),
            output_language: Some("text".to_owned()),
            status: CommandStatus::Success,
        },
    );
}

fn complete_worker_turn(fixture: &WorkerFixture, child: &str) {
    let token = {
        let inner = fixture.state.inner.lock().expect("state lock");
        inner
            .find_session_index(child)
            .and_then(|index| inner.sessions[index].runtime.runtime_token())
    }
    .expect("attached fixture runtime");
    fixture
        .state
        .finish_turn_ok_if_runtime_matches(child, &token)
        .expect("production turn completion");
}

fn worker_packet(fixture: &WorkerFixture, child: &str, status: &str, notes: &str) {
    child_text(
        fixture,
        child,
        Author::Assistant,
        &format!(
            "## Result\nStatus: {status}\n\nSummary:\nWorker handoff.\n\nFindings:\n- None\n\nNotes:\n{notes}"
        ),
    );
}

fn finish_worker(fixture: &WorkerFixture, child: &str, status: &str, notes: &str) {
    worker_packet(fixture, child, status, notes);
    complete_worker_turn(fixture, child);
}

async fn get_json(
    fixture: &WorkerFixture,
    parent: &str,
    delegation: &str,
    suffix: &str,
) -> (StatusCode, Value) {
    request_json(
        &app_router(fixture.state.clone()),
        Request::builder()
            .uri(format!(
                "/api/sessions/{parent}/delegations/{delegation}/{suffix}"
            ))
            .body(Body::empty())
            .expect("GET request"),
    )
    .await
}

async fn assert_previous_report_visible(fixture: &WorkerFixture, delegation: &str, sentinel: &str) {
    let (status, result) = get_json(fixture, &fixture.parent, delegation, "result").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(
        result_notes(&result).contains(sentinel),
        "prior compact positive control: {result}"
    );
    let (status, page) = get_json(
        fixture,
        &fixture.parent,
        delegation,
        "result/output?limitBytes=8192",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["summaryFallback"], false);
    assert!(
        page["output"]
            .as_str()
            .expect("prior output")
            .contains(sentinel),
        "prior output positive control: {page}"
    );
}

fn result_notes(value: &Value) -> String {
    value["result"]["notes"]
        .as_array()
        .map(|notes| {
            notes
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn assert_unavailable_notes(value: &Value) {
    let notes = value["result"]["notes"].as_array().expect("notes");
    for prefix in [
        "Git handoff: unavailable",
        "Child-reported native test outcome: unavailable",
    ] {
        assert!(
            notes
                .iter()
                .any(|note| note.as_str().is_some_and(|note| note.starts_with(prefix))),
            "missing separate {prefix} entry: {value}"
        );
    }
}

fn observe_child_path(fixture: &WorkerFixture, child: &str, path: &str) {
    let id = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        inner.next_message_id()
    };
    push_child_message(
        fixture,
        child,
        Message::FileChanges {
            id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            title: "Fixture watcher observation".to_owned(),
            files: vec![FileChangeSummaryEntry {
                path: path.to_owned(),
                kind: WorkspaceFileChangeKind::Modified,
            }],
        },
    );
}

fn install_captured_followup_runtime(
    fixture: &WorkerFixture,
) -> mpsc::Receiver<CodexRuntimeCommand> {
    let (runtime, input_rx, _process) = test_shared_codex_runtime("worker-reporting-followup");
    install_single_wire_codex_fixture(&fixture.state, Some(runtime));
    input_rx
}

fn output_page_on_current_thread_with_window_probe(
    state: &AppState,
    parent: &str,
    delegation: &str,
) -> (DelegationResultOutputResponse, bool) {
    let hit_cold_window = Arc::new(AtomicBool::new(false));
    let hit_cold_window_hook = hit_cold_window.clone();
    TEST_RESULT_OUTPUT_AFTER_WINDOW_CHECK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            hit_cold_window_hook.store(true, Ordering::SeqCst);
        }));
    });
    let page = state
        .get_delegation_result_output(parent, delegation, 0, 8192)
        .expect("synchronous output page on hook thread");
    TEST_RESULT_OUTPUT_AFTER_WINDOW_CHECK.with(|slot| {
        slot.borrow_mut().take();
    });
    (page, hit_cold_window.load(Ordering::SeqCst))
}

#[tokio::test]
async fn handoff_borrows_unrelated_large_message_bodies_under_state_lock() {
    let (fixture, delegation_id, child, _) = start_worker().await;
    let (result, copied) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&child).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        for message in [
            Message::Text {
                id: "large-handoff-text".into(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "unrelated transcript body".repeat(16 * 1024),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            },
            Message::Command {
                id: "large-handoff-output".into(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                command: "cargo test report".into(),
                command_language: Some("shell".into()),
                output: "unrelated command output".repeat(16 * 1024),
                output_language: Some("text".into()),
                status: CommandStatus::Success,
            },
            Message::FileChanges {
                id: "handoff-observation".into(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "observed change".into(),
                files: vec![FileChangeSummaryEntry {
                    path: "current-attempt.rs".into(),
                    kind: WorkspaceFileChangeKind::Modified,
                }],
            },
        ] {
            push_message_on_record(record, message);
        }
        // The observer must distinguish shared-body consumption from borrowing.
        let (owned, control_clones) = MessageSequence::observe_shared_body_clones(|| {
            record
                .session
                .messages
                .clone()
                .into_iter()
                .collect::<Vec<_>>()
        });
        let control_count = owned.len();
        drop(owned);
        let delegation = inner
            .delegations
            .iter()
            .find(|entry| entry.id == delegation_id)
            .unwrap();
        let mut result: DelegationResult = serde_json::from_value(json!({
            "delegationId": delegation_id, "childSessionId": child,
            "status": "completed", "summary": "handoff",
        }))
        .unwrap();
        let (_, copied) = MessageSequence::observe_shared_body_clones(|| {
            record_worker_handoff(&inner, delegation, &mut result);
        });
        (result, (copied, control_clones, control_count))
    };
    assert_eq!(
        copied.1, copied.2,
        "shared consuming control must exercise body copies"
    );
    assert!(copied.1 >= 3);
    assert_eq!(result.commands_run.len(), 1);
    assert_eq!(result.commands_run[0].command, "cargo test report");
    assert_eq!(result.observed_workspace_changes, ["current-attempt.rs"]);
    assert_eq!(
        copied.0, 0,
        "handoff metadata must not clone transcript bodies under StateInner"
    );
}

fn assert_source_metadata(value: &Value, fixture: &WorkerFixture, base: &str) {
    assert_eq!(
        value["result"]["baseRevision"], base,
        "host-recorded base: {value}"
    );
    assert_eq!(
        value["result"]["worktreePath"],
        fixture.worktree.to_string_lossy().as_ref()
    );
}

#[tokio::test]
async fn delegation_worker_handoff_prompt_requests_git_locator_and_honest_test_provenance() {
    let fixture = WorkerFixture::new();
    let (status, body) = fixture.spawn("worker", fixture.isolated_policy(None)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let prompt = match recv_within_guard(&fixture.input_rx, "worker guidance").expect("prompt") {
        CodexRuntimeCommand::Prompt { command, .. } => command.prompt,
        _ => panic!("expected worker prompt"),
    };
    assert!(prompt.contains(body["delegation"]["baseRevision"].as_str().expect("base")));
    for required in [
        "Notes:",
        "git diff",
        "untracked",
        "child-reported",
        "host-recorded verification",
        "unavailable",
    ] {
        assert!(prompt.contains(required), "missing {required}: {prompt}");
    }
    let record = {
        let inner = fixture.state.inner.lock().expect("state lock");
        inner.delegations.first().cloned()
    }
    .expect("worker record");
    let mut reviewer = record.clone();
    reviewer.mode = DelegationMode::Reviewer;
    reviewer.write_policy = DelegationWritePolicy::ReadOnly;
    let reviewer_prompt = build_delegation_prompt(&reviewer);
    assert!(reviewer_prompt.contains("Write policy: read-only"));
    assert!(!reviewer_prompt.contains("Worker handoff"));
}

#[tokio::test]
async fn delegation_worker_handoff_followup_repeats_guidance_without_changing_parent_text() {
    for (mode, expanded) in [
        ("worker", None),
        ("worker", Some("Expanded task detail")),
        ("explorer", None),
    ] {
        let fixture = WorkerFixture::new();
        let (status, body) = fixture.spawn(mode, fixture.isolated_policy(None)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let delegation = body["delegation"]["id"].as_str().expect("delegation");
        let child = body["childSession"]["id"].as_str().expect("child");
        recv_within_guard(&fixture.input_rx, "initial prompt").expect("initial delivery");
        finish_worker(&fixture, child, "completed", "- Initial attempt only.");
        let (_, previous) = get_json(&fixture, &fixture.parent, delegation, "result").await;
        assert!(
            fixture
                .state
                .followup_delegation(&fixture.parent, delegation, String::new())
                .is_err()
        );
        let (_, unchanged) = get_json(&fixture, &fixture.parent, delegation, "result").await;
        assert_eq!(
            unchanged["result"], previous["result"],
            "rejection keeps the prior result"
        );

        let input_rx = install_captured_followup_runtime(&fixture);
        let original = "Do the next task without changing its authority.";
        fixture
            .state
            .followup_delegation_request(
                &fixture.parent,
                delegation,
                SendMessageRequest {
                    text: original.to_owned(),
                    expanded_text: expanded.map(str::to_owned),
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("accepted follow-up");
        let prompt = match recv_within_guard(&input_rx, "follow-up prompt").expect("delivery") {
            CodexRuntimeCommand::Prompt {
                session_id,
                command,
            } => {
                assert_eq!(session_id, child);
                command.prompt
            }
            _ => panic!("expected follow-up prompt"),
        };
        assert!(prompt.contains(expanded.unwrap_or(original)), "{prompt}");
        if mode == "worker" {
            assert_eq!(prompt.matches("Worker handoff:").count(), 1, "{prompt}");
            for required in ["Git handoff:", "Child-reported native test outcome:"] {
                assert!(prompt.contains(required), "missing {required}: {prompt}");
            }
            assert!(prompt.contains(body["delegation"]["baseRevision"].as_str().expect("base")));
            assert!(prompt.contains(fixture.worktree.to_string_lossy().as_ref()));
        } else {
            assert!(
                !prompt.contains("Worker handoff:"),
                "non-Worker follow-up changed: {prompt}"
            );
        }
        let transcript = {
            let inner = fixture.state.inner.lock().expect("state lock");
            let index = inner.find_session_index(child).expect("child record");
            inner.sessions[index]
                .session
                .messages
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::Text {
                        author: Author::You,
                        text,
                        expanded_text,
                        ..
                    } => Some((text.clone(), expanded_text.clone())),
                    _ => None,
                })
        }
        .expect("follow-up transcript");
        assert_eq!(
            transcript.0, original,
            "host guidance must not replace the parent's visible task"
        );
        if mode == "worker" {
            assert!(
                transcript
                    .1
                    .as_deref()
                    .is_some_and(|text| text.contains("Worker handoff:"))
            );
        } else {
            assert_eq!(transcript.1.as_deref(), expanded);
        }
    }
}

#[tokio::test]
async fn delegation_worker_handoff_canceled_queued_followup_applies_guidance_to_successor() {
    let (fixture, delegation, child, base) = start_worker().await;
    finish_worker(&fixture, &child, "completed", "- Initial attempt only.");
    let (reset_project, reset_generation) = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let project = inner
            .create_project(
                Some("Worker successor reset".to_owned()),
                fixture.worktree.to_string_lossy().into_owned(),
                default_local_remote_id(),
            )
            .id;
        inner.sessions[index].session.project_id = Some(project.clone());
        let generation = inner
            .engram_project_resets
            .claim(&project)
            .expect("resource reset owner");
        (project, generation)
    };
    let admitted = fixture
        .state
        .followup_delegation(
            &fixture.parent,
            &delegation,
            "Canceled queued follow-up".to_owned(),
        )
        .expect("queued follow-up");
    let canceled_id = admitted
        .delegation
        .queued_followup_prompt_id
        .expect("queued identity");
    let replacement = "Replacement queued task after cancel.";
    let (status, queued_body): (StatusCode, Value) = request_json(
        &app_router(fixture.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{child}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "text": replacement, "origin": "human" }).to_string(),
            ))
            .expect("replacement prompt request"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued_body}");
    let successor_id = {
        let inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        inner.sessions[index]
            .queued_prompts
            .iter()
            .find(|queued| queued.pending_prompt.text == replacement)
            .map(|queued| queued.pending_prompt.id.clone())
    }
    .expect("queued replacement prompt");

    fixture
        .state
        .cancel_queued_prompt(&child, &canceled_id)
        .expect("cancel original queued follow-up");
    {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let d_index = inner
            .find_delegation_index(&delegation)
            .expect("delegation");
        assert_eq!(inner.delegations[d_index].status, DelegationStatus::Running);
        assert_eq!(
            inner.delegations[d_index]
                .queued_followup_prompt_id
                .as_deref(),
            Some(successor_id.as_str())
        );
        assert!(
            inner
                .engram_project_resets
                .release(&reset_project, reset_generation)
        );
    }

    let input_rx = install_captured_followup_runtime(&fixture);
    let started = fixture
        .state
        .start_next_queued_turn_off_lock(&child, true, false)
        .expect("promote successor")
        .expect("queued successor turn");
    assert!(matches!(
        deliver_turn_dispatch(&fixture.state, started.dispatch),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let prompt = match recv_within_guard(&input_rx, "successor prompt").expect("delivery") {
        CodexRuntimeCommand::Prompt {
            session_id,
            command,
        } => {
            assert_eq!(session_id, child);
            command.prompt
        }
        _ => panic!("expected successor prompt"),
    };
    assert!(prompt.contains(replacement), "{prompt}");
    assert_eq!(prompt.matches("Worker handoff:").count(), 1, "{prompt}");
    for required in ["Git handoff:", "Child-reported native test outcome:"] {
        assert!(prompt.contains(required), "missing {required}: {prompt}");
    }
    assert!(prompt.contains(&base), "{prompt}");
    assert!(prompt.contains(fixture.worktree.to_string_lossy().as_ref()));

    let visible = {
        let inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        inner.sessions[index]
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    id,
                    author: Author::You,
                    text,
                    ..
                } if id == &successor_id => Some(text.clone()),
                _ => None,
            })
    }
    .expect("promoted successor transcript entry");
    assert_eq!(
        visible, replacement,
        "transferring Worker guidance must keep the successor's visible text intact"
    );
}

#[tokio::test]
async fn delegation_worker_handoff_batched_peer_replacement_preserves_guidance_at_dispatch() {
    let (fixture, delegation, child, base) = start_worker().await;
    finish_worker(&fixture, &child, "completed", "- Initial attempt only.");
    let peer_sender = test_session_id(&fixture.state, Agent::Codex);
    let (reset_project, reset_generation) = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let project = inner
            .create_project(
                Some("Worker peer batch reset".to_owned()),
                fixture.worktree.to_string_lossy().into_owned(),
                default_local_remote_id(),
            )
            .id;
        inner.sessions[index].session.project_id = Some(project.clone());
        let generation = inner
            .engram_project_resets
            .claim(&project)
            .expect("resource reset owner");
        (project, generation)
    };
    let admitted = fixture
        .state
        .followup_delegation(
            &fixture.parent,
            &delegation,
            "Original queued follow-up to cancel".to_owned(),
        )
        .expect("queued follow-up");
    let canceled_id = admitted
        .delegation
        .queued_followup_prompt_id
        .expect("queued identity");

    let first_peer = "First peer replacement instruction.";
    let (status, body): (StatusCode, Value) = request_json(
        &app_router(fixture.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{child}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "text": first_peer, "sourceSessionId": peer_sender }).to_string(),
            ))
            .expect("first peer request"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let successor_id = {
        let inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        inner.sessions[index]
            .queued_prompts
            .iter()
            .find(|queued| queued.pending_prompt.text.contains(first_peer))
            .map(|queued| queued.pending_prompt.id.clone())
    }
    .expect("queued peer successor");

    fixture
        .state
        .cancel_queued_prompt(&child, &canceled_id)
        .expect("cancel original queued follow-up");

    let second_peer = "Second peer message batched before promotion.";
    let (status, body): (StatusCode, Value) = request_json(
        &app_router(fixture.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{child}/messages"))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "text": second_peer, "sourceSessionId": peer_sender }).to_string(),
            ))
            .expect("second peer request"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let batched = inner.sessions[index]
            .queued_prompts
            .iter()
            .find(|queued| queued.pending_prompt.id == successor_id)
            .expect("batched successor entry");
        assert!(batched.pending_prompt.text.contains(first_peer));
        assert!(batched.pending_prompt.text.contains(second_peer));
        assert!(
            batched.pending_prompt.expanded_text.is_none(),
            "positive control: peer batching rebuilds the entry and clears expanded_text"
        );
        assert!(
            inner
                .engram_project_resets
                .release(&reset_project, reset_generation)
        );
    }

    let input_rx = install_captured_followup_runtime(&fixture);
    let started = fixture
        .state
        .start_next_queued_turn_off_lock(&child, true, false)
        .expect("promote batched successor")
        .expect("queued batched turn");
    assert!(matches!(
        deliver_turn_dispatch(&fixture.state, started.dispatch),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let prompt = match recv_within_guard(&input_rx, "batched successor prompt").expect("delivery") {
        CodexRuntimeCommand::Prompt {
            session_id,
            command,
        } => {
            assert_eq!(session_id, child);
            command.prompt
        }
        _ => panic!("expected batched successor prompt"),
    };
    assert!(prompt.contains(first_peer), "{prompt}");
    assert!(prompt.contains(second_peer), "{prompt}");
    assert_eq!(prompt.matches("Worker handoff:").count(), 1, "{prompt}");
    for required in ["Git handoff:", "Child-reported native test outcome:"] {
        assert!(prompt.contains(required), "missing {required}: {prompt}");
    }
    assert!(prompt.contains(&base), "{prompt}");
    assert!(prompt.contains(fixture.worktree.to_string_lossy().as_ref()));

    let visible = {
        let inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        inner.sessions[index]
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::Text {
                    id,
                    author: Author::You,
                    text,
                    ..
                } if id == &successor_id => Some(text.clone()),
                _ => None,
            })
    }
    .expect("promoted batched successor transcript entry");
    assert!(visible.contains(first_peer) && visible.contains(second_peer));
    assert!(
        !visible.contains("Worker handoff:"),
        "dispatch guidance must stay in expanded_text rather than altering visible text"
    );
}

#[tokio::test]
async fn delegation_worker_handoff_failed_packet_notes_follow_the_status_selector() {
    for (runtime_error, newer_packet) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let (fixture, delegation, child, _) = start_worker().await;
        finish_worker(
            &fixture,
            &child,
            "completed",
            "- Git handoff: previous-success-sentinel.diff.\n- Child-reported native test outcome: previous-success-sentinel exit=0.",
        );
        assert_previous_report_visible(&fixture, &delegation, "previous-success-sentinel").await;
        install_delegation_codex_runtime(&fixture.state, "selected-packet-followup");
        fixture
            .state
            .followup_delegation(
                &fixture.parent,
                &delegation,
                "Current failure attempt".to_owned(),
            )
            .expect("started follow-up");
        child_text(
            &fixture,
            &child,
            Author::Assistant,
            "## Result\nStatus: failed\n\nSummary:\nfailure-A\n\nNotes:\n- Git handoff: failure-A.diff.\n- Child-reported native test outcome: failure-A exit=7.",
        );
        child_text(
            &fixture,
            &child,
            Author::Assistant,
            "A trailing assistant status chunk.",
        );
        if newer_packet {
            child_text(
                &fixture,
                &child,
                Author::Assistant,
                "## Result\nStatus: failed\n\nSummary:\nfailure-B\n\nNotes:\n- Git handoff: failure-B.diff.\n- Child-reported native test outcome: failure-B exit=9.",
            );
        }
        if runtime_error {
            {
                let mut inner = fixture.state.inner.lock().expect("state lock");
                let index = inner.find_session_index(&child).expect("child");
                let record = inner.session_mut_by_index(index).expect("record");
                record.session.status = SessionStatus::Error;
                record.session.preview = "new-runtime-error-control".to_owned();
            }
            fixture
                .state
                .refresh_delegation_for_child_session(&child)
                .expect("runtime failure settlement");
        } else {
            complete_worker_turn(&fixture, &child);
        }
        let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
        assert_eq!(result["result"]["status"], "failed");
        assert!(
            !serde_json::to_string(&result["result"])
                .expect("result JSON")
                .contains("previous-success-sentinel")
        );
        if runtime_error && !newer_packet {
            assert_eq!(result["result"]["summary"], "new-runtime-error-control");
            assert!(!result_notes(&result).contains("failure-A"));
            assert_unavailable_notes(&result);
        } else {
            let selected = if newer_packet {
                "failure-B"
            } else {
                "failure-A"
            };
            let exit = if newer_packet { 9 } else { 7 };
            assert_eq!(result["result"]["summary"], selected);
            let notes = result["result"]["notes"].as_array().expect("notes");
            for expected in [
                format!("Git handoff: {selected}.diff."),
                format!("Child-reported native test outcome: {selected} exit={exit}."),
            ] {
                assert!(
                    notes
                        .iter()
                        .any(|note| note.as_str() == Some(expected.as_str())),
                    "{result}"
                );
            }
            if newer_packet {
                assert!(!result_notes(&result).contains("failure-A"));
            }
            assert!(
                !notes
                    .iter()
                    .any(|note| note.as_str().is_some_and(|note| note
                        .starts_with("Git handoff: unavailable")
                        || note.starts_with("Child-reported native test outcome: unavailable"))),
                "{result}"
            );
        }
        let (_, page) = get_json(
            &fixture,
            &fixture.parent,
            &delegation,
            "result/output?limitBytes=8192",
        )
        .await;
        assert!(
            !page["output"]
                .as_str()
                .expect("output")
                .contains("previous-success-sentinel")
        );
    }
}

#[tokio::test]
async fn delegation_worker_handoff_promoted_queued_followup_has_only_current_evidence() {
    let (fixture, delegation, child, _) = start_worker().await;
    child_command(&fixture, &child, "old-attempt-only command");
    observe_child_path(&fixture, &child, "old-attempt-only.rs");
    finish_worker(
        &fixture,
        &child,
        "failed",
        "- Git handoff: old-attempt-only.diff.\n- Child-reported native test outcome: old-attempt-only exit=7.",
    );
    assert_previous_report_visible(&fixture, &delegation, "old-attempt-only").await;
    install_delegation_codex_runtime(&fixture.state, "promoted-worker-followup");
    let (reset_project, reset_generation) = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let project = inner
            .create_project(
                Some("Promoted worker reset".to_owned()),
                fixture.worktree.to_string_lossy().into_owned(),
                default_local_remote_id(),
            )
            .id;
        inner.sessions[index].session.project_id = Some(project.clone());
        let generation = inner
            .engram_project_resets
            .claim(&project)
            .expect("resource reset owner");
        assert!(session_resource_reset_in_progress(
            &inner,
            &inner.sessions[index]
        ));
        (project, generation)
    };
    let admitted = fixture
        .state
        .followup_delegation(
            &fixture.parent,
            &delegation,
            "Run this queued task".to_owned(),
        )
        .expect("queued follow-up");
    let prompt_id = admitted
        .delegation
        .queued_followup_prompt_id
        .expect("queued identity");
    let boundary_absent = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let absent = !inner.sessions[index]
            .session
            .messages
            .iter()
            .any(|message| message.id() == prompt_id);
        assert!(
            inner
                .engram_project_resets
                .release(&reset_project, reset_generation)
        );
        absent
    };
    assert!(
        boundary_absent,
        "queued fixture must start without its prompt in the transcript"
    );
    let started = fixture
        .state
        .start_next_queued_turn_off_lock(&child, true, false)
        .expect("promotion")
        .expect("queued turn");
    assert!(matches!(
        deliver_turn_dispatch(&fixture.state, started.dispatch),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let promoted = {
        let inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        inner.sessions[index]
            .session
            .messages
            .iter()
            .any(|message| message.id() == prompt_id)
    };
    assert!(
        promoted,
        "the exact admitted id must have entered the transcript"
    );
    child_command(&fixture, &child, "new-attempt-only command");
    observe_child_path(&fixture, &child, "new-attempt-only.rs");
    finish_worker(
        &fixture,
        &child,
        "completed",
        "- Git handoff: new-attempt-only.diff.\n- Child-reported native test outcome: new-attempt-only exit=0.",
    );
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(result["result"]["workerOutputUnavailable"], false);
    assert_eq!(
        result["result"]["commandsRun"],
        json!([{ "command": "new-attempt-only command", "status": "success" }])
    );
    assert_eq!(
        result["result"]["observedWorkspaceChanges"],
        json!(["new-attempt-only.rs"])
    );
    assert!(
        !serde_json::to_string(&result["result"])
            .expect("JSON")
            .contains("old-attempt-only")
    );
    let (_, page) = get_json(
        &fixture,
        &fixture.parent,
        &delegation,
        "result/output?limitBytes=8192",
    )
    .await;
    assert_eq!(page["summaryFallback"], false);
    assert!(
        page["output"]
            .as_str()
            .expect("output")
            .contains("new-attempt-only")
    );
    assert!(
        !page["output"]
            .as_str()
            .expect("output")
            .contains("old-attempt-only")
    );
}

#[tokio::test]
async fn delegation_worker_handoff_started_followup_failure_and_cancel_exclude_old_evidence() {
    for canceled in [false, true] {
        let (fixture, delegation, child, _) = start_worker().await;
        child_command(&fixture, &child, "previous-only command");
        observe_child_path(&fixture, &child, "previous-only.rs");
        finish_worker(
            &fixture,
            &child,
            "completed",
            "- Git handoff: previous-only.diff.\n- Child-reported native test outcome: previous-only exit=0.",
        );
        assert_previous_report_visible(&fixture, &delegation, "previous-only").await;
        install_delegation_codex_runtime(&fixture.state, "started-terminal-worker-followup");
        fixture
            .state
            .followup_delegation(
                &fixture.parent,
                &delegation,
                "A started new task".to_owned(),
            )
            .expect("started follow-up");
        child_command(&fixture, &child, "current-only command");
        observe_child_path(&fixture, &child, "current-only.rs");
        if canceled {
            fixture
                .state
                .cancel_delegation(&fixture.parent, &delegation)
                .expect("cancel started follow-up");
        } else {
            finish_worker(
                &fixture,
                &child,
                "failed",
                "- Git handoff: current-only.diff.\n- Child-reported native test outcome: current-only exit=9.",
            );
        }
        let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
        assert_eq!(
            result["result"]["status"],
            if canceled { "canceled" } else { "failed" }
        );
        assert_eq!(result["result"]["workerOutputUnavailable"], false);
        assert!(
            !serde_json::to_string(&result["result"])
                .expect("JSON")
                .contains("previous-only")
        );
        if canceled {
            assert!(
                result["result"]
                    .get("commandsRun")
                    .is_none_or(|commands| commands.as_array().is_some_and(Vec::is_empty)),
                "cancel deliberately omits commands: {result}"
            );
            assert_unavailable_notes(&result);
        } else {
            assert_eq!(
                result["result"]["commandsRun"],
                json!([{ "command": "current-only command", "status": "success" }])
            );
            assert!(result_notes(&result).contains("current-only exit=9"));
        }
        assert_eq!(
            result["result"]["observedWorkspaceChanges"],
            json!(["current-only.rs"])
        );
        let (_, page) = get_json(
            &fixture,
            &fixture.parent,
            &delegation,
            "result/output?limitBytes=8192",
        )
        .await;
        assert!(
            !page["output"]
                .as_str()
                .expect("output")
                .contains("previous-only")
        );
    }
}

#[tokio::test]
async fn delegation_worker_handoff_started_prompt_eviction_has_unknown_attribution() {
    let (fixture, delegation, child, _) = start_worker().await;
    child_command(&fixture, &child, "unattributed-retained command");
    observe_child_path(&fixture, &child, "unattributed-retained.rs");
    worker_packet(
        &fixture,
        &child,
        "completed",
        "- Git handoff: unattributed-retained.diff.\n- Child-reported native test outcome: unattributed-retained exit=0.\n- workerOutputUnavailable: false (child prose).",
    );
    let (delivery_before, delivery_after) = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let record = inner.session_mut_by_index(index).expect("record");
        let boundary = record
            .session
            .messages
            .iter()
            .rposition(|message| message.user_prompt_text().is_some())
            .expect("prompt");
        let retained = record.session.messages.len() - boundary - 1;
        // This attempt was actually dispatched. Evict only resident coverage,
        // not promotion/delivery facts. A later durable-attempt carrier may
        // recover attribution; today's limitation must still never leak Notes.
        let before = record.prompt_deliveries.clone();
        trim_retained_session_messages(record, retained);
        (before, record.prompt_deliveries.clone())
    };
    assert_eq!(
        serde_json::to_value(delivery_after).expect("delivery after eviction"),
        serde_json::to_value(delivery_before).expect("delivery before eviction"),
        "eviction must not manufacture a never-dispatched attempt by clearing receipts"
    );
    complete_worker_turn(&fixture, &child);
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(result["result"]["workerOutputUnavailable"], true);
    for field in ["commandsRun", "observedWorkspaceChanges", "changedFiles"] {
        assert!(
            result["result"]
                .get(field)
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
            "{field}: {result}"
        );
    }
    assert_unavailable_notes(&result);
    assert!(!result_notes(&result).contains("unattributed-retained"));
    let (sync_page, hit_cold_window) = output_page_on_current_thread_with_window_probe(
        &fixture.state,
        &fixture.parent,
        &delegation,
    );
    assert!(
        !hit_cold_window,
        "summary-only Worker output must not hydrate or validate the cold child transcript window"
    );
    assert!(sync_page.summary_fallback);
    assert_eq!(sync_page.output, result["result"]["summary"]);
    let (_, page) = get_json(
        &fixture,
        &fixture.parent,
        &delegation,
        "result/output?limitBytes=8192",
    )
    .await;
    assert_eq!(page["summaryFallback"], true);
    assert_eq!(page["output"], result["result"]["summary"]);
    let loaded = load_state(&fixture.state.persistence_path)
        .expect("reload")
        .expect("state");
    let saved = loaded
        .delegations
        .iter()
        .find(|record| record.id == delegation)
        .and_then(|record| record.result.as_ref())
        .expect("saved result");
    assert_eq!(saved.worker_output_unavailable, Some(true));
    assert!(
        !saved
            .notes
            .iter()
            .any(|note| note.contains("unattributed-retained"))
    );
}

#[tokio::test]
async fn delegation_worker_handoff_failed_findings_respect_attempt_attribution() {
    // Unattributed failed Worker packet after prompt eviction: suppress
    // unattributed findings alongside notes and raw paging while keeping
    // findingsIncomplete=true and workerOutputUnavailable=true.
    let (fixture, delegation, child, _) = start_worker().await;
    child_text(
        &fixture,
        &child,
        Author::Assistant,
        "## Result\nStatus: failed\n\nSummary:\nWorker failed.\n\nFindings:\n- **Low · Error text is misleading.**\n\nNotes:\n- Git handoff: unattributed.diff.",
    );
    {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("child");
        let record = inner.session_mut_by_index(index).expect("record");
        let boundary = record
            .session
            .messages
            .iter()
            .rposition(|message| message.user_prompt_text().is_some())
            .expect("prompt");
        let retained = record.session.messages.len() - boundary - 1;
        trim_retained_session_messages(record, retained);
    }
    complete_worker_turn(&fixture, &child);
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(result["result"]["status"], "failed");
    assert_eq!(result["result"]["workerOutputUnavailable"], true);
    assert_eq!(result["result"]["findingsIncomplete"], true);
    assert!(
        result["result"]
            .get("findings")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
        "unattributed Worker findings must be suppressed when attempt boundary is unavailable: {result}"
    );
    assert_unavailable_notes(&result);

    // Attributable failed Worker packet with current prompt intact preserves
    // its recognized finding alongside findingsIncomplete=true.
    let (attr_fixture, attr_delegation, attr_child, _) = start_worker().await;
    child_text(
        &attr_fixture,
        &attr_child,
        Author::Assistant,
        "## Result\nStatus: failed\n\nSummary:\nWorker failed.\n\nFindings:\n- **Low · Error text is misleading.**\n\nNotes:\n- Git handoff: attributable.diff.",
    );
    complete_worker_turn(&attr_fixture, &attr_child);
    let (_, attr_result) = get_json(
        &attr_fixture,
        &attr_fixture.parent,
        &attr_delegation,
        "result",
    )
    .await;
    assert_eq!(attr_result["result"]["status"], "failed");
    assert_eq!(attr_result["result"]["workerOutputUnavailable"], false);
    assert_eq!(attr_result["result"]["findingsIncomplete"], true);
    let findings = attr_result["result"]["findings"]
        .as_array()
        .expect("findings array");
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0]["severity"], "Low");
}

#[tokio::test]
async fn delegation_worker_handoff_legacy_absent_flag_preserves_output_route() {
    let (fixture, delegation, child, _) = start_worker().await;
    finish_worker(
        &fixture,
        &child,
        "completed",
        "- Git handoff: legacy-route.diff.\n- Child-reported native test outcome: unavailable.\n- workerOutputUnavailable: true (child prose).",
    );
    let loaded = load_state(&fixture.state.persistence_path)
        .expect("reload")
        .expect("state");
    assert_eq!(
        loaded
            .delegations
            .iter()
            .find(|record| record.id == delegation)
            .and_then(|record| record.result.as_ref())
            .expect("saved result")
            .worker_output_unavailable,
        Some(false)
    );
    {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner
            .find_delegation_index(&delegation)
            .expect("delegation");
        inner.delegations[index]
            .result
            .as_mut()
            .expect("terminal result")
            .worker_output_unavailable = None;
        inner.mark_delegation_mutated(index);
        fixture
            .state
            .commit_locked(&mut inner)
            .expect("persist legacy field absence");
    }
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert!(result["result"].get("workerOutputUnavailable").is_none());
    let (sync_page, hit_cold_window) = output_page_on_current_thread_with_window_probe(
        &fixture.state,
        &fixture.parent,
        &delegation,
    );
    assert!(
        hit_cold_window,
        "positive control: ordinary output selection must traverse the transcript window check"
    );
    assert!(!sync_page.summary_fallback);
    assert!(sync_page.output.contains("legacy-route.diff"));
    let (_, page) = get_json(
        &fixture,
        &fixture.parent,
        &delegation,
        "result/output?limitBytes=8192",
    )
    .await;
    assert_eq!(page["summaryFallback"], false);
    assert!(
        page["output"]
            .as_str()
            .expect("legacy output")
            .contains("legacy-route.diff")
    );
    let loaded = load_state(&fixture.state.persistence_path)
        .expect("legacy reload")
        .expect("state");
    assert_eq!(
        loaded
            .delegations
            .iter()
            .find(|record| record.id == delegation)
            .and_then(|record| record.result.as_ref())
            .expect("legacy result")
            .worker_output_unavailable,
        None
    );
}

#[tokio::test]
async fn delegation_worker_handoff_result_exposes_host_basis_and_parent_scoped_paged_output() {
    let (fixture, delegation, child, base) = start_worker().await;
    let notes = format!(
        "- Git handoff: git -C \"{}\" diff {base}; uncommitted workspace locator, not snapshot.\n- Child-reported native test outcome: unavailable (not run).\n- workerOutputUnavailable: true (child prose, not host attribution).",
        fixture.worktree.display()
    );
    finish_worker(&fixture, &child, "completed", &notes);
    let (status, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_source_metadata(&result, &fixture, &base);
    assert_eq!(result["result"]["delegationId"], delegation);
    assert_eq!(result["result"]["childSessionId"], child);
    assert_eq!(result["result"]["workerOutputUnavailable"], false);
    assert!(result_notes(&result).contains("Git handoff:"));
    let unrelated = test_session_id(&fixture.state, Agent::Codex);
    let (denied, _) = get_json(&fixture, &unrelated, &delegation, "result").await;
    assert_eq!(denied, StatusCode::NOT_FOUND);
    let (denied, _) = get_json(&fixture, &unrelated, &delegation, "result/output").await;
    assert_eq!(denied, StatusCode::NOT_FOUND);
    let mut offset = 0;
    let mut output = String::new();
    loop {
        let (status, page) = get_json(
            &fixture,
            &fixture.parent,
            &delegation,
            &format!("result/output?offsetBytes={offset}&limitBytes=256"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        assert_eq!(page["delegationId"], delegation);
        assert_eq!(page["childSessionId"], child);
        assert_eq!(page["summaryFallback"], false);
        output.push_str(page["output"].as_str().expect("output page"));
        if page["complete"] == true {
            break;
        }
        let next = page["nextOffsetBytes"].as_u64().expect("next byte offset");
        assert!(next > offset);
        offset = next;
    }
    assert!(output.contains(&notes));
}

#[tokio::test]
async fn delegation_worker_handoff_native_success_and_failure_remain_child_reported() {
    for expected in [0, 1] {
        let (fixture, delegation, child, _) = start_worker().await;
        if expected == 1 {
            fs::write(fixture.worktree.join("README.md"), "edited\n").expect("child edit");
        }
        // This is a real local native result; the provider report is scripted.
        let native = git_command()
            .arg("-C")
            .arg(&fixture.worktree)
            .args(["diff", "--exit-code", "--", "README.md"])
            .output()
            .expect("native Git");
        assert_eq!(native.status.code(), Some(expected));
        let artifact = fixture.worktree.join("native-test-output.txt");
        fs::write(&artifact, &native.stdout).expect("fixture-owned native output");
        let note = format!(
            "- Child-reported native test outcome: git diff --exit-code -- README.md; exit={expected}; artifact={}.\n- Git handoff: unavailable (test-only fixture).",
            artifact.display()
        );
        finish_worker(&fixture, &child, "completed", &note);
        let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
        let notes = result_notes(&result);
        assert!(notes.contains(&format!("exit={expected}")), "{result}");
        assert!(notes.contains("not host-recorded verification"), "{result}");
        assert_eq!(result["result"]["workerOutputUnavailable"], false);
    }
}

#[tokio::test]
async fn delegation_worker_handoff_missing_report_does_not_promote_command_success() {
    let (fixture, delegation, child, _) = start_worker().await;
    child_command(&fixture, &child, "cargo test old-transcript-status");
    finish_worker(
        &fixture,
        &child,
        "completed",
        "- No handoff evidence supplied.",
    );
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_unavailable_notes(&result);
    assert_eq!(
        result["result"]["commandsRun"],
        json!([{
            "command": "cargo test old-transcript-status", "status": "success"
        }])
    );
    assert!(
        result_notes(&result).contains("not host-recorded verification"),
        "{result}"
    );
}

#[tokio::test]
async fn delegation_worker_handoff_followup_excludes_previous_native_claim_and_commands() {
    let (fixture, delegation, child, _) = start_worker().await;
    child_command(&fixture, &child, "cargo test first-attempt-only");
    finish_worker(
        &fixture,
        &child,
        "completed",
        "- Git handoff: first-attempt-only.\n- Child-reported native test outcome: first-attempt-only exit=0.",
    );
    let (_, first) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(first["result"]["status"], "completed");
    install_delegation_codex_runtime(&fixture.state, "worker-handoff-followup-runtime");
    let (status, response): (StatusCode, Value) = request_json(
        &app_router(fixture.state.clone()),
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{}/delegations/{delegation}/followup",
                fixture.parent
            ))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"message":"Now a separate follow-up; no new test was run."}"#,
            ))
            .expect("follow-up request"),
    )
    .await;
    assert!(status.is_success(), "{status}: {response}");
    child_command(&fixture, &child, "git status current-attempt-only");
    finish_worker(
        &fixture,
        &child,
        "completed",
        "- No native test was run for this follow-up.",
    );
    let (_, current) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    let commands = current["result"]["commandsRun"]
        .as_array()
        .expect("current commands");
    assert!(
        commands.iter().all(|entry| !entry["command"]
            .as_str()
            .unwrap_or_default()
            .contains("first-attempt-only")),
        "{current}"
    );
    assert!(
        commands
            .iter()
            .any(|entry| entry["command"] == "git status current-attempt-only")
    );
    assert!(!result_notes(&current).contains("first-attempt-only"));
    assert!(
        result_notes(&current)
            .to_ascii_lowercase()
            .contains("unavailable")
    );
    let (_, page) = get_json(
        &fixture,
        &fixture.parent,
        &delegation,
        "result/output?limitBytes=8192",
    )
    .await;
    assert!(
        !page["output"]
            .as_str()
            .expect("current output")
            .contains("first-attempt-only")
    );
    let mut trimmed = {
        let inner = fixture.state.inner.lock().expect("state lock");
        inner
            .sessions
            .iter()
            .find(|record| record.session.id == child)
            .map(|record| record.session.clone())
    }
    .expect("child snapshot");
    trimmed
        .messages
        .retain(|message| message.user_prompt_text().is_none());
    assert!(
        worker_current_attempt_start(&trimmed).is_none(),
        "a missing prompt must not fall back to the whole transcript"
    );
}

#[tokio::test]
async fn delegation_worker_handoff_failure_and_cancel_keep_basis_and_honest_availability() {
    for canceled in [false, true] {
        let (fixture, delegation, child, base) = start_worker().await;
        if canceled {
            fixture
                .state
                .cancel_delegation(&fixture.parent, &delegation)
                .expect("cancel");
        } else {
            finish_worker(
                &fixture,
                &child,
                "failed",
                "- Git handoff: unavailable (blocked).\n- Child-reported native test outcome: exit=7; failed fixture check.",
            );
        }
        let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
        assert_source_metadata(&result, &fixture, &base);
        assert_eq!(
            result["result"]["status"],
            if canceled { "canceled" } else { "failed" }
        );
        let notes = result_notes(&result);
        assert!(
            notes.to_ascii_lowercase().contains("unavailable"),
            "{result}"
        );
        if !canceled {
            assert!(
                notes.contains("exit=7"),
                "failed native report lost: {result}"
            );
        }
        assert!(fixture.worktree.join(".git").is_file());
    }
}

async fn assert_unstarted_followup_handoff(prior_status: &str, canceled: bool) {
    let (fixture, delegation, child, base) = start_worker().await;
    child_command(&fixture, &child, "cargo test previous-attempt-only");
    let id = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        inner.next_message_id()
    };
    push_child_message(
        &fixture,
        &child,
        Message::FileChanges {
            id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            title: "Previous attempt observations".to_owned(),
            files: vec![FileChangeSummaryEntry {
                path: "previous-attempt-only.rs".to_owned(),
                kind: WorkspaceFileChangeKind::Modified,
            }],
        },
    );
    finish_worker(
        &fixture,
        &child,
        prior_status,
        "- Git handoff: previous-attempt-only.\n- Child-reported native test outcome: previous-attempt-only exit=7.\n- workerOutputUnavailable: false (child prose).",
    );
    let (_, previous) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(previous["result"]["status"], prior_status);
    assert_previous_report_visible(&fixture, &delegation, "previous-attempt-only").await;
    assert_eq!(previous["result"]["workerOutputUnavailable"], false);
    assert!(result_notes(&previous).contains("previous-attempt-only"));
    assert_eq!(
        previous["result"]["commandsRun"][0]["command"],
        "cargo test previous-attempt-only"
    );
    assert!(
        previous["result"]["observedWorkspaceChanges"]
            .as_array()
            .expect("previous observations")
            .iter()
            .any(|path| path == "previous-attempt-only.rs")
    );

    install_delegation_codex_runtime(&fixture.state, "unstarted-worker-followup");
    let (reset_project, reset_generation) = {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        let index = inner.find_session_index(&child).expect("worker child");
        assert!(matches!(
            inner.sessions[index].session.status,
            SessionStatus::Idle | SessionStatus::Error
        ));
        assert!(matches!(
            inner.sessions[index].runtime,
            SessionRuntime::None
        ));
        let project = inner
            .create_project(
                Some("Queued worker reset".to_owned()),
                fixture.worktree.to_string_lossy().into_owned(),
                default_local_remote_id(),
            )
            .id;
        inner.sessions[index].session.project_id = Some(project.clone());
        let generation = inner
            .engram_project_resets
            .claim(&project)
            .expect("resource reset owner");
        assert!(session_resource_reset_in_progress(
            &inner,
            &inner.sessions[index]
        ));
        if let Some(index) = inner.find_session_index(&fixture.parent) {
            inner.sessions[index].session.status = SessionStatus::Active;
        }
        (project, generation)
    };
    let release_reset = || {
        let mut inner = fixture.state.inner.lock().expect("state lock");
        assert!(
            inner
                .engram_project_resets
                .release(&reset_project, reset_generation)
        );
        let index = inner.find_session_index(&child).expect("worker child");
        assert!(!session_resource_reset_in_progress(
            &inner,
            &inner.sessions[index]
        ));
    };
    let admitted = fixture
        .state
        .followup_delegation(
            &fixture.parent,
            &delegation,
            "A new queued attempt".to_owned(),
        )
        .expect("accepted queued follow-up");
    assert_eq!(admitted.delegation.status, DelegationStatus::Running);
    let prompt_id = admitted
        .delegation
        .queued_followup_prompt_id
        .expect("queued identity");
    let boundary_absent = {
        let inner = fixture.state.inner.lock().expect("state lock");
        inner.find_session_index(&child).is_some_and(|index| {
            let child = &inner.sessions[index];
            child
                .queued_prompts
                .iter()
                .any(|queued| queued.pending_prompt.id == prompt_id)
                && !child
                    .session
                    .messages
                    .iter()
                    .any(|message| message.id() == prompt_id)
        })
    };
    assert!(
        boundary_absent,
        "admitted prompt must not be in the transcript yet"
    );
    fixture
        .state
        .create_delegation_wait(
            &fixture.parent,
            CreateDelegationWaitRequest {
                delegation_ids: vec![delegation.clone()],
                mode: DelegationWaitMode::All,
                title: None,
            },
        )
        .expect("parent wait for this attempt");
    if canceled {
        fixture
            .state
            .cancel_delegation(&fixture.parent, &delegation)
            .expect("cancel queued attempt");
        release_reset();
    } else {
        // Force the same delayed-start failure seam as the existing admission
        // regression: test_app_state forbids spawning a missing runtime.
        release_reset();
        install_single_wire_codex_fixture(&fixture.state, None);
        {
            let mut inner = fixture.state.inner.lock().expect("state lock");
            if let Some(index) = inner.find_session_index(&child) {
                inner.sessions[index].session.status = SessionStatus::Idle;
                inner.sessions[index].runtime = SessionRuntime::None;
            }
        }
        let error = fixture
            .state
            .start_next_queued_turn_off_lock(&child, true, false)
            .err()
            .expect("delayed runtime startup must fail before promotion");
        assert!(format!("{error:#}").contains("spawn"), "{error:#}");
    }
    let (status, current) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert_eq!(status, StatusCode::OK, "{current}");
    assert_source_metadata(&current, &fixture, &base);
    assert_eq!(
        current["result"]["status"],
        if canceled { "canceled" } else { "failed" }
    );
    assert_eq!(current["result"]["workerOutputUnavailable"], true);
    for field in ["commandsRun", "observedWorkspaceChanges", "changedFiles"] {
        assert!(
            current["result"]
                .get(field)
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty)),
            "{field}: {current}"
        );
    }
    let notes = current["result"]["notes"].as_array().expect("host notes");
    assert!(notes.iter().any(|note| {
        note.as_str()
            .is_some_and(|note| note.starts_with("Git handoff: unavailable"))
    }));
    assert!(
        notes.iter().any(|note| note.as_str().is_some_and(
            |note| note.starts_with("Child-reported native test outcome: unavailable")
        ))
    );
    assert!(result_notes(&current).contains("attempt did not start"));
    assert!(!result_notes(&current).contains("previous-attempt-only"));
    let (_, page) = get_json(
        &fixture,
        &fixture.parent,
        &delegation,
        "result/output?limitBytes=8192",
    )
    .await;
    assert_eq!(page["summaryFallback"], true, "{page}");
    assert_eq!(page["output"], current["result"]["summary"]);
    assert!(
        !page["output"]
            .as_str()
            .expect("fallback")
            .contains("previous-attempt-only")
    );
    let fan_in = {
        let inner = fixture.state.inner.lock().expect("state lock");
        inner
            .find_session_index(&fixture.parent)
            .map(|index| {
                inner.sessions[index]
                    .queued_prompts
                    .iter()
                    .map(|queued| queued.pending_prompt.text.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    assert!(!fan_in.is_empty(), "terminal wait must queue parent fan-in");
    assert!(
        fan_in
            .iter()
            .all(|text| !text.contains("previous-attempt-only"))
    );
    assert!(
        fan_in
            .iter()
            .any(|text| text.contains("attempt did not start"))
    );
    let loaded = load_state(&fixture.state.persistence_path)
        .expect("SQLite reload")
        .expect("state");
    let saved = loaded
        .delegations
        .iter()
        .find(|record| record.id == delegation)
        .and_then(|record| record.result.as_ref())
        .expect("saved terminal result");
    assert_eq!(saved.worker_output_unavailable, Some(true));
    assert!(
        !serde_json::to_string(saved)
            .expect("saved JSON")
            .contains("previous-attempt-only")
    );
}

#[tokio::test]
async fn delegation_worker_handoff_completed_then_queued_start_failure_has_no_old_evidence() {
    assert_unstarted_followup_handoff("completed", false).await;
}

#[tokio::test]
async fn delegation_worker_handoff_failed_then_queued_start_failure_has_no_old_evidence() {
    assert_unstarted_followup_handoff("failed", false).await;
}

#[tokio::test]
async fn delegation_worker_handoff_completed_then_queued_cancel_has_no_old_evidence() {
    assert_unstarted_followup_handoff("completed", true).await;
}

#[tokio::test]
async fn delegation_worker_handoff_failed_then_queued_cancel_has_no_old_evidence() {
    assert_unstarted_followup_handoff("failed", true).await;
}

#[tokio::test]
async fn delegation_worker_handoff_new_file_diff_is_explicit_and_parent_git_is_untouched() {
    let (fixture, delegation, child, base) = start_worker().await;
    fs::write(fixture.source.join("parent-only.txt"), "keep parent dirt\n").expect("parent dirt");
    let parent_head = run_git_test_command_output(&fixture.source, &["rev-parse", "HEAD"]);
    let parent_tree = run_git_test_command_output(&fixture.source, &["write-tree"]);
    let parent_status = run_git_test_command_output(
        &fixture.source,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    );
    fs::write(
        fixture.worktree.join("new-worker-file.txt"),
        "worker change\n",
    )
    .expect("new worker file");
    let plain = run_git_test_command_output(&fixture.worktree, &["diff", &base]);
    assert!(
        !plain.contains("new-worker-file.txt"),
        "ordinary diff omits untracked files"
    );
    // Explicit child-side preparation, never a side effect of completing/GET.
    run_git_test_command(
        &fixture.worktree,
        &["add", "-N", "--", "new-worker-file.txt"],
    );
    let diff = run_git_test_command_output(&fixture.worktree, &["diff", "--binary", &base]);
    assert!(diff.contains("new-worker-file.txt") && diff.contains("+worker change"));
    let child_index = fs::read(run_git_test_command_output(
        &fixture.worktree,
        &["rev-parse", "--git-path", "index"],
    ))
    .expect("child index");
    finish_worker(
        &fixture,
        &child,
        "completed",
        &format!(
            "- Git handoff: git diff --binary {base}; new-worker-file.txt explicitly included with child-side intent-to-add, mutable workspace locator.\n- Child-reported native test outcome: unavailable."
        ),
    );
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    assert!(result_notes(&result).contains("intent-to-add"));
    assert_eq!(
        run_git_test_command_output(&fixture.source, &["rev-parse", "HEAD"]),
        parent_head
    );
    assert_eq!(
        run_git_test_command_output(&fixture.source, &["write-tree"]),
        parent_tree
    );
    assert_eq!(
        run_git_test_command_output(
            &fixture.source,
            &["status", "--porcelain=v1", "--untracked-files=all"]
        ),
        parent_status
    );
    assert_eq!(
        fs::read_to_string(fixture.source.join("parent-only.txt")).expect("parent file"),
        "keep parent dirt\n"
    );
    assert_eq!(
        run_git_test_command_output(&fixture.worktree, &["rev-parse", "HEAD"]),
        base
    );
    assert_eq!(
        fs::read(run_git_test_command_output(
            &fixture.worktree,
            &["rev-parse", "--git-path", "index"]
        ))
        .expect("retained child index"),
        child_index
    );
    assert!(fixture.worktree.join(".git").is_file());
}

#[tokio::test]
async fn delegation_worker_handoff_persistence_and_legacy_result_shape_remain_compatible() {
    let (fixture, delegation, child, base) = start_worker().await;
    finish_worker(
        &fixture,
        &child,
        "completed",
        "- Git handoff: unavailable.\n- Child-reported native test outcome: unavailable.",
    );
    let (_, result) = get_json(&fixture, &fixture.parent, &delegation, "result").await;
    let saved = {
        let inner = fixture.state.inner.lock().expect("state lock");
        persist_state(&fixture.state.persistence_path, &inner)
    };
    saved.expect("synchronous persistence snapshot");
    let mut loaded = load_state(&fixture.state.persistence_path)
        .expect("SQLite load")
        .expect("state");
    let loaded_result = loaded
        .delegations
        .iter()
        .find(|record| record.id == delegation)
        .and_then(|record| record.result.as_ref())
        .expect("persisted terminal worker result");
    let value = serde_json::to_value(loaded_result).expect("result JSON");
    assert_eq!(value["baseRevision"], base);
    assert_eq!(value["workerOutputUnavailable"], false);
    assert_eq!(
        value["worktreePath"],
        fixture.worktree.to_string_lossy().as_ref()
    );
    let mut legacy = result["result"].clone();
    let object = legacy.as_object_mut().expect("legacy object");
    object.remove("baseRevision");
    object.remove("worktreePath");
    object.remove("workerOutputUnavailable");
    let decoded: DelegationResult = serde_json::from_value(legacy).expect("legacy result");
    let reencoded = serde_json::to_value(&decoded).expect("legacy reserialization");
    assert!(reencoded.get("baseRevision").is_none());
    assert!(reencoded.get("worktreePath").is_none());
    assert!(reencoded.get("workerOutputUnavailable").is_none());
    let index = loaded
        .find_delegation_index(&delegation)
        .expect("loaded delegation");
    loaded.delegations[index].result = Some(Box::new(decoded));
    loaded.mark_delegation_mutated(index);
    persist_state(&fixture.state.persistence_path, &loaded).expect("persist legacy result");
    let legacy_loaded = load_state(&fixture.state.persistence_path)
        .expect("legacy reload")
        .expect("state");
    let result = legacy_loaded
        .delegations
        .iter()
        .find(|record| record.id == delegation)
        .and_then(|record| record.result.as_ref())
        .expect("legacy persisted result");
    assert_eq!(result.worker_output_unavailable, None);
    assert!(
        serde_json::to_value(result)
            .expect("legacy JSON")
            .get("workerOutputUnavailable")
            .is_none()
    );
}
