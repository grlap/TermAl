// Claude and Codex session lifecycle: creation, asynchronous Stop, and kill semantics.
//
// Agent processes start lazily when the user sends the first prompt;
// creating a session alone must not start a runtime. Codex sessions can
// share a single runtime, so killing one must not tear down siblings even
// when the `turn/interrupt` JSON-RPC call fails. Local Codex sessions are
// also added to a rediscovery ignore list so they cannot silently return
// after restart.
//
// Production surfaces under test: `StateInner::create_session`,
// `AppState::request_stop_session`, `AppState::kill_session`, and the Axum
// Stop/kill routes in `src/api/mod.rs`.

use super::*;

fn assert_stopped_orchestrator_boot_delta(has_orchestrator_prompt: bool) {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("boot-stopped-orchestrator-delta");
    let path = root.path().join("termal.sqlite");
    let cwd = normalize_local_user_facing_path(root.path().to_string_lossy().as_ref());
    let mut original = StateInner::new();
    let project = original.create_project(None, cwd.clone(), LOCAL_REMOTE_ID.to_owned());
    let child = original
        .create_session(Agent::Claude, None, cwd, Some(project.id.clone()), None)
        .session
        .id;
    let record = original.session_mut(&child).unwrap();
    push_message_on_record(
        record,
        Message::Text {
            id: "durable-child-output".into(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: "Already durable stopped child output".into(),
            expanded_text: None,
            source: None,
            attachments: vec![],
        },
    );
    let prompt = |id: &str| PendingPrompt {
        id: id.into(),
        timestamp: stamp_now(),
        text: id.into(),
        expanded_text: None,
        source: None,
        attachments: vec![],
        engram_interrupted: false,
        is_engram_retained: false,
    };
    queue_prompt_on_record(record, prompt("keep-user-prompt"), vec![]);
    if has_orchestrator_prompt {
        queue_orchestrator_prompt_on_record(record, prompt("remove-orchestrator-prompt"), vec![]);
    }
    record.session.status = SessionStatus::Idle;
    let template =
        orchestrator_template_from_draft("stopped-template", sample_orchestrator_template_draft())
            .unwrap();
    original.orchestrator_instances.push(OrchestratorInstance {
        id: "stopped-instance".into(),
        remote_id: None,
        remote_orchestrator_id: None,
        template_id: template.id.clone(),
        project_id: project.id,
        template_snapshot: template,
        status: OrchestratorInstanceStatus::Stopped,
        session_instances: vec![OrchestratorSessionInstance {
            template_session_id: "planner".into(),
            session_id: child.clone(),
            last_completion_revision: None,
            last_delivered_completion_revision: None,
        }],
        pending_transitions: vec![],
        created_at: stamp_orchestrator_template_now(),
        error_message: None,
        completed_at: Some(stamp_orchestrator_template_now()),
        stop_in_progress: false,
        active_session_ids_during_stop: None,
        stopped_session_ids_during_stop: vec![],
    });
    persist_state(&path, &original).unwrap();

    let (restored, connection) = load_state_for_boot(&path).unwrap();
    let restored = restored.unwrap();
    let record = &restored.sessions[restored.find_session_index(&child).unwrap()];
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert_eq!(record.session.messages.len(), 1);
    assert_eq!(record.queued_prompts.len(), 1);
    assert_eq!(
        record.queued_prompts[0].pending_prompt.id,
        "keep-user-prompt"
    );
    let delta = collect_persist_delta_from_shared_state(&StateMutex::new(restored), 0);
    let expected = if has_orchestrator_prompt {
        vec![child.clone()]
    } else {
        vec![]
    };
    let selected = delta
        .changed_sessions
        .iter()
        .map(|row| row.session.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        selected, expected,
        "a stopped child is selected only when boot actually removes an orchestrator prompt"
    );
    drop(connection);
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    persist_observe_delta(&delta);
    let mut cache = SqlitePersistConnectionCache::new();
    let mut timings = PersistTickTimings::default();
    persist_delta_via_cache_timed(&mut cache, &path, &delta, &mut timings).unwrap();
    scope.finish(true, &timings);
    let snapshot = observer.snapshot_at(std::time::Instant::now());
    let counts = &snapshot.recent[0].counts;
    assert!(counts.payload_measured);
    assert_eq!(
        counts.changed_sessions,
        usize::from(has_orchestrator_prompt)
    );
    if !has_orchestrator_prompt {
        assert_eq!(counts.retained_messages, 0);
        assert_eq!(counts.message_bytes, 0);
    }
    eprintln!(
        "stopped-orchestrator first tick: cleanup={} changed_sessions={} retained_messages={} message_bytes={}",
        has_orchestrator_prompt,
        counts.changed_sessions,
        counts.retained_messages,
        counts.message_bytes
    );
    drop(cache);
    let connection = open_sqlite_state_connection_unconfigured(&path).unwrap();
    let (rows, _, _) = load_session_records_from_sqlite_with_skipped(&connection, &path).unwrap();
    let durable = rows.iter().find(|row| row.session.id == child).unwrap();
    assert_eq!(
        durable.queued_prompts.len(),
        1,
        "the actual delta must persist the queue cleanup"
    );
    assert_eq!(
        durable.queued_prompts[0].pending_prompt.id,
        "keep-user-prompt"
    );
    drop(connection);
    let (reopened, _) = load_state_for_boot(&path).unwrap();
    let reopened = reopened.unwrap();
    let record = &reopened.sessions[reopened.find_session_index(&child).unwrap()];
    assert_eq!(record.queued_prompts.len(), 1);
    assert_eq!(
        record.queued_prompts[0].pending_prompt.id,
        "keep-user-prompt"
    );
    assert_eq!(record.session.messages.len(), 1);
    assert_eq!(
        record.mutation_stamp, 0,
        "the durable cleanup must not be stamped again"
    );
    let next_delta = collect_persist_delta_from_shared_state(&StateMutex::new(reopened), 0);
    assert!(
        next_delta.changed_sessions.is_empty(),
        "the next clean boot must select no child"
    );
}

#[test]
fn stopped_orchestrator_clean_boot_skips_durable_child() {
    assert_stopped_orchestrator_boot_delta(false);
}

#[test]
fn stopped_orchestrator_boot_persists_actual_queue_cleanup() {
    assert_stopped_orchestrator_boot_delta(true);
}

#[test]
fn boot_recovery_keeps_unchanged_sessions_out_of_the_first_persist_delta() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("boot-recovery-dirty-rows");
    let path = root.path().join("termal.sqlite");
    let mut original = StateInner::new();
    let mut unchanged = Vec::new();
    for agent in [Agent::Claude, Agent::Codex] {
        let id = original
            .create_session(
                agent,
                None,
                root.path().to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id;
        let record = original.session_mut(&id).unwrap();
        push_message_on_record(
            record,
            Message::Text {
                id: format!("stored-{id}"),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Already durable completed output".into(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
        record.session.status = SessionStatus::Idle;
        unchanged.push(id);
    }
    let interrupted = original
        .create_session(
            Agent::Claude,
            None,
            root.path().to_string_lossy().into_owned(),
            None,
            None,
        )
        .session
        .id;
    original.session_mut(&interrupted).unwrap().session.status = SessionStatus::Active;
    persist_state(&path, &original).unwrap();

    let (restored, connection) = load_state_for_boot(&path).unwrap();
    let restored = restored.unwrap();
    for id in &unchanged {
        let record = &restored.sessions[restored.find_session_index(id).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert_eq!(record.session.messages.len(), 1);
    }
    let recovered = &restored.sessions[restored.find_session_index(&interrupted).unwrap()];
    assert_eq!(recovered.session.status, SessionStatus::Error);
    assert!(
        !recovered.session.messages.is_empty(),
        "real interruption recovery still persists its notice"
    );
    let delta = collect_persist_delta_from_shared_state(&StateMutex::new(restored), 0);
    let selected = delta
        .changed_sessions
        .iter()
        .map(|row| row.session.id.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        selected,
        vec![interrupted],
        "boot recovery must not dirty already durable, unchanged local sessions"
    );
    // The production writer starts with an empty body cache. Selection must
    // avoid replay even without a baseline learned by a previous tick.
    drop(connection);
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    persist_observe_delta(&delta);
    let mut cache = SqlitePersistConnectionCache::new();
    let mut timings = PersistTickTimings::default();
    persist_delta_via_cache_timed(&mut cache, &path, &delta, &mut timings).unwrap();
    scope.finish(true, &timings);
    let snapshot = observer.snapshot_at(std::time::Instant::now());
    let counts = &snapshot.recent[0].counts;
    assert_eq!(counts.changed_sessions, 1);
    assert_eq!(
        counts.retained_messages, 1,
        "the selected recovered row contains one notice"
    );
    assert!(counts.message_bytes > 0);
    eprintln!(
        "boot-recovery first tick: changed_sessions={} retained_messages={} message_bytes={}",
        counts.changed_sessions, counts.retained_messages, counts.message_bytes
    );
}

#[test]
fn clean_boot_with_unchanged_codex_discovery_serializes_no_durable_transcript() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("boot-codex-noop");
    let path = root.path().join("termal.sqlite");
    let cwd = normalize_local_user_facing_path(root.path().to_string_lossy().as_ref());
    let thread = DiscoveredCodexThread {
        id: "already-imported".into(),
        cwd: cwd.clone(),
        archived: false,
        title: "Imported thread".into(),
        model: None,
        reasoning_effort: None,
        sandbox_mode: None,
        approval_policy: None,
    };
    let mut original = StateInner::new();
    original.import_discovered_codex_threads(&cwd, vec![thread.clone()]);
    let id = original.sessions[0].session.id.clone();
    push_message_on_record(
        original.session_mut(&id).unwrap(),
        Message::Text {
            id: "durable-body".into(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: "Already durable output".into(),
            expanded_text: None,
            source: None,
            attachments: vec![],
        },
    );
    persist_state(&path, &original).unwrap();
    let (restored, connection) = load_state_for_boot(&path).unwrap();
    let mut restored = restored.unwrap();
    restored.import_discovered_codex_threads(&cwd, vec![thread]);
    let delta = collect_persist_delta_from_shared_state(&StateMutex::new(restored), 0);
    assert!(
        delta.changed_sessions.is_empty(),
        "unchanged discovery must not dirty its session"
    );
    drop(connection);
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    persist_observe_delta(&delta);
    let mut cache = SqlitePersistConnectionCache::new();
    let mut timings = PersistTickTimings::default();
    persist_delta_via_cache_timed(&mut cache, &path, &delta, &mut timings).unwrap();
    scope.finish(true, &timings);
    let snapshot = observer.snapshot_at(std::time::Instant::now());
    let counts = &snapshot.recent[0].counts;
    assert!(counts.payload_measured);
    assert_eq!(counts.changed_sessions, 0);
    assert_eq!(counts.retained_messages, 0);
    assert_eq!(counts.message_bytes, 0);
}

#[test]
fn plain_unpaused_resume_is_idempotent_but_a_paused_human_head_keeps_its_stop_owner() {
    let (state, receiver) = super::delegation_support::test_app_state_with_delegation_codex_runtime(
        "plain-resume-order",
    );
    let session = test_session_id(&state, Agent::Codex);
    let generation = {
        let mut inner = state.inner.lock().unwrap();
        assert!(engram_project_for_session_locked(&inner, &session).is_none());
        let record = inner.session_mut(&session).unwrap();
        record.session.status = SessionStatus::Active;
        record.queued_prompts.clear();
        record.set_auto_dispatch_blocked(false);
        record.active_turn_generation
    };
    for _ in 0..2 {
        state.resume_session_queue(&session).unwrap();
        assert!(receiver.try_recv().is_err());
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Active);
        assert_eq!(record.active_turn_generation, generation);
        assert!(!record.orchestrator_auto_dispatch_blocked);
        assert!(record.queued_prompts.is_empty());
    }
    {
        let mut inner = state.inner.lock().unwrap();
        queue_prompt_on_record_with_source(
            inner.session_mut(&session).unwrap(),
            PendingPrompt {
                id: "paused-human-after-plain-resume".into(),
                timestamp: stamp_now(),
                text: "keep this prompt behind Stop".into(),
                expanded_text: None,
                source: None,
                attachments: vec![],
                engram_interrupted: false,
                is_engram_retained: false,
            },
            vec![],
            QueuedPromptSource::Human,
        );
    }
    let (_, stop) = state
        .begin_requested_stop_session(&session, &StopSessionOptions::default())
        .unwrap();
    assert!(stop.is_some(), "the production Stop owner must be claimed");
    let (queue, stop_generation) = {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
        assert!(record.orchestrator_auto_dispatch_blocked && record.runtime_stop_in_progress);
        (
            serde_json::to_value(&record.queued_prompts).unwrap(),
            record.runtime_stop_generation,
        )
    };
    let error = state
        .resume_session_queue(&session)
        .err()
        .expect("the paused Human head must preserve its Stop owner");
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(receiver.try_recv().is_err());
    let inner = state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&session).unwrap()];
    assert_eq!(record.session.status, SessionStatus::Stopping);
    assert_eq!(record.active_turn_generation, generation);
    assert_eq!(record.runtime_stop_generation, stop_generation);
    assert!(record.orchestrator_auto_dispatch_blocked && record.runtime_stop_in_progress);
    assert_eq!(serde_json::to_value(&record.queued_prompts).unwrap(), queue);
}

// pins the claude session defaults applied by
// `StateInner::create_session`: model `"default"`, approval mode
// `Ask`, effort `Default`, and no codex-flavoured policy fields.
// guards against accidental drift in the claude starter profile.
#[test]
fn creates_claude_sessions_with_default_ask_mode() {
    let mut inner = StateInner::new();

    let record = inner.create_session(Agent::Claude, None, "/tmp".to_owned(), None, None);

    assert_eq!(record.session.model, "default");
    assert_eq!(
        record.session.claude_approval_mode,
        Some(ClaudeApprovalMode::Ask)
    );
    assert_eq!(
        record.session.claude_effort,
        Some(ClaudeEffortLevel::Default)
    );
    assert_eq!(record.session.approval_policy, None);
    assert_eq!(record.session.sandbox_mode, None);
}

// A process can exit after persisting Stopping but before its background
// worker records completion. Boot must route that state through the same
// interrupted-turn recovery as Active/Approval rather than leaving a session
// permanently stuck in Stopping.
#[test]
fn boot_recovers_a_persisted_stopping_session_as_interrupted() {
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(Agent::Claude, None, "/tmp".to_owned(), None, None)
        .session
        .id
        .clone();
    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    inner.sessions[index].session.status = SessionStatus::Stopping;
    inner.sessions[index].session.preview = SESSION_STOPPING_MESSAGE.to_owned();

    inner.recover_interrupted_sessions();

    let record = inner
        .find_session_index(&session_id)
        .and_then(|index| inner.sessions.get(index))
        .expect("recovered session should remain");
    assert_eq!(record.session.status, SessionStatus::Error);
    assert!(
        record
            .session
            .preview
            .contains("restarted while this session was stopping")
    );
    assert!(record.session.messages.iter().any(|message| matches!(
        message,
        Message::Text { text, .. }
            if text.contains("restarted while this session was stopping")
    )));
}

// pins that the sentinel `"default"` model tells the cli layer to
// omit `--model` entirely so Claude Code picks its own default,
// while explicit models are forwarded and claude-specific flags
// (plan mode, effort, resume) serialize correctly. This also pins
// the VS Code-style persistent stdio contract: no `-p` one-shot mode.
#[test]
fn claude_default_model_delegates_to_claude_cli_default() {
    assert_eq!(Agent::Claude.default_model(), "default");
    assert_eq!(claude_cli_model_arg("default"), None);
    assert_eq!(claude_cli_model_arg(" Default "), None);
    assert_eq!(claude_cli_model_arg("opus"), Some("opus"));
    assert_eq!(
        parse_claude_effort_level("xhigh"),
        Some(ClaudeEffortLevel::XHigh)
    );
    assert_eq!(
        serde_json::to_string(&ClaudeEffortLevel::XHigh).unwrap(),
        "\"xhigh\""
    );
    assert_eq!(
        claude_cli_persistent_args(
            "opus",
            ClaudeApprovalMode::Plan,
            ClaudeEffortLevel::High,
            Some("claude-session"),
        ),
        vec![
            "--model",
            "opus",
            "--print",
            "--verbose",
            "--output-format",
            "stream-json",
            "--setting-sources",
            "user,project,local",
            "--no-chrome",
            "--input-format",
            "stream-json",
            "--include-hook-events",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--replay-user-messages",
            "--permission-mode",
            "plan",
            "--effort",
            "high",
            "--resume",
            "claude-session",
        ],
    );
    let xhigh_args = claude_cli_persistent_args(
        "opus",
        ClaudeApprovalMode::Ask,
        ClaudeEffortLevel::XHigh,
        None,
    );
    assert!(
        xhigh_args
            .windows(2)
            .any(|pair| pair[0] == "--effort" && pair[1] == "xhigh")
    );
    assert_eq!(
        claude_cli_persistent_args(
            " default ",
            ClaudeApprovalMode::Ask,
            ClaudeEffortLevel::Default,
            None,
        ),
        vec![
            "--print",
            "--verbose",
            "--output-format",
            "stream-json",
            "--setting-sources",
            "user,project,local",
            "--no-chrome",
            "--input-format",
            "stream-json",
            "--include-hook-events",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--replay-user-messages",
        ],
    );
}

// pins that `AppState::create_session` honours non-default claude
// knobs from the request: `claude_approval_mode = Plan` and
// `claude_effort = High` land on the returned record.
// guards against the dispatcher silently falling back to the
// default ask profile.
#[test]
fn creates_claude_sessions_with_requested_plan_mode() {
    let state = test_app_state();

    let response = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Claude),
            name: Some("Plan Claude".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: None,
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: None,
            claude_approval_mode: Some(ClaudeApprovalMode::Plan),
            claude_effort: Some(ClaudeEffortLevel::High),
            gemini_approval_mode: None,
        })
        .unwrap();
    let session = &response.session;

    assert_eq!(session.claude_approval_mode, Some(ClaudeApprovalMode::Plan));
    assert_eq!(session.claude_effort, Some(ClaudeEffortLevel::High));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == response.session_id)
        .expect("created Claude session should exist");
    assert!(!record.hidden);
    assert!(
        matches!(record.runtime, SessionRuntime::None),
        "creating a Claude session must not start its runtime before the first prompt",
    );
    assert!(
        inner
            .sessions
            .iter()
            .all(|record| !(record.hidden && record.session.agent == Agent::Claude)),
        "creating a Claude session must not allocate a hidden background session",
    );
}

#[test]
fn lightweight_test_state_rejects_direct_claude_runtime_spawning() {
    let state = test_app_state();
    let result = spawn_claude_runtime(
        state,
        "session-no-real-claude".to_owned(),
        "/tmp".to_owned(),
        Agent::Claude.default_model().to_owned(),
        ClaudeApprovalMode::Ask,
        ClaudeEffortLevel::Default,
        None,
        String::new(),
        None,
        false,
        None,
    );

    let err = match result {
        Ok(_) => panic!("lightweight test state must not start a real Claude runtime"),
        Err(err) => err,
    };
    assert_eq!(
        err.to_string(),
        "agent runtime spawning is disabled for this AppState"
    );
}

#[test]
fn apply_agent_process_env_sets_termal_identity_and_clears_ineligible_engram_identity() {
    let termal = termal_agent_process_env_with_command(
        "C:/TermAl/termal.exe",
        "session-agent-env",
        "http://127.0.0.1:9876/",
    );
    assert_eq!(termal[TERMAL_SESSION_ID_ENV], "session-agent-env");
    assert_eq!(termal[TERMAL_BASE_URL_ENV], "http://127.0.0.1:9876");
    assert_eq!(termal[TERMAL_CLI_ENV], "C:/TermAl/termal.exe");

    let expected_engram = BTreeMap::from([
        (ENGRAM_HOME_ENV.to_owned(), "C:/engram-home".to_owned()),
        (ENGRAM_ACTOR_ID_ENV.to_owned(), "dev/claude".to_owned()),
        (
            ENGRAM_ACTOR_CONTEXT_ENV.to_owned(),
            "agent=claude;model=test;reasoning=high".to_owned(),
        ),
        (
            ENGRAM_SESSION_ID_ENV.to_owned(),
            "session-agent-env".to_owned(),
        ),
    ]);
    let descriptor = TermalDelegationMcpStdioConfig {
        command: "engram".to_owned(),
        args: Vec::new(),
        env: expected_engram.clone(),
    };

    let explicit_env = |command: &Command, name: &str| {
        command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new(name))
            .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
    };

    let mut eligible = Command::new("eligible-agent");
    for name in TERMAL_AGENT_PROCESS_ENV_NAMES {
        eligible.env(name, "stale-parent-value");
    }
    for name in ENGRAM_AGENT_PROCESS_ENV_NAMES {
        eligible.env(name, "stale-parent-value");
    }
    apply_agent_process_env(&mut eligible, Some(&termal), Some(&descriptor))
        .expect("eligible agent environment should apply");
    for (name, value) in termal.iter().chain(&expected_engram) {
        assert_eq!(
            explicit_env(&eligible, name),
            Some(Some(value.clone())),
            "eligible agent must receive the same `{name}` value as its MCP child"
        );
    }

    let mut context_free_env = expected_engram.clone();
    context_free_env.remove(ENGRAM_ACTOR_CONTEXT_ENV);
    let context_free_descriptor = TermalDelegationMcpStdioConfig {
        command: "engram".to_owned(),
        args: Vec::new(),
        env: context_free_env,
    };
    let mut context_free = Command::new("context-free-agent");
    context_free.env(ENGRAM_ACTOR_CONTEXT_ENV, "stale-parent-value");
    apply_agent_process_env(
        &mut context_free,
        Some(&termal),
        Some(&context_free_descriptor),
    )
    .expect("optional actor context may be absent");
    assert_eq!(
        explicit_env(&context_free, ENGRAM_ACTOR_CONTEXT_ENV),
        Some(None),
        "an absent optional context must still erase an inherited stale value"
    );

    let mut ineligible = Command::new("ineligible-agent");
    for name in ENGRAM_AGENT_PROCESS_ENV_NAMES {
        ineligible.env(name, "stale-parent-value");
    }
    apply_agent_process_env(&mut ineligible, Some(&termal), None)
        .expect("ineligible agent environment should be cleared");
    for (name, value) in &termal {
        assert_eq!(explicit_env(&ineligible, name), Some(Some(value.clone())));
    }
    for name in ENGRAM_AGENT_PROCESS_ENV_NAMES {
        assert_eq!(
            explicit_env(&ineligible, name),
            Some(None),
            "ineligible agents must explicitly remove inherited `{name}`"
        );
    }

    let mut shared_process = Command::new("shared-agent-process");
    for name in TERMAL_AGENT_PROCESS_ENV_NAMES
        .into_iter()
        .chain(ENGRAM_AGENT_PROCESS_ENV_NAMES)
    {
        shared_process.env(name, "stale-parent-value");
    }
    apply_agent_process_env(&mut shared_process, None, None)
        .expect("a shared process should scrub session-scoped identity");
    for name in TERMAL_AGENT_PROCESS_ENV_NAMES
        .into_iter()
        .chain(ENGRAM_AGENT_PROCESS_ENV_NAMES)
    {
        assert_eq!(
            explicit_env(&shared_process, name),
            Some(None),
            "shared processes must explicitly remove inherited `{name}`"
        );
    }
}

#[test]
fn apply_agent_process_env_scrubs_inherited_codex_launch_identity() {
    let termal = termal_agent_process_env_with_command(
        "C:/TermAl/termal.exe",
        "session-non-codex",
        "http://127.0.0.1:9876/",
    );
    let descriptor = TermalDelegationMcpStdioConfig {
        command: "engram".to_owned(),
        args: Vec::new(),
        env: BTreeMap::from([
            (ENGRAM_HOME_ENV.to_owned(), "C:/engram-home".to_owned()),
            (ENGRAM_ACTOR_ID_ENV.to_owned(), "dev/claude".to_owned()),
            (
                ENGRAM_SESSION_ID_ENV.to_owned(),
                "session-non-codex".to_owned(),
            ),
        ]),
    };
    let explicit_env = |command: &Command, name: &str| {
        command
            .get_envs()
            .find(|(key, _)| *key == std::ffi::OsStr::new(name))
            .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
    };

    for (label, termal_arg, engram_arg) in [
        ("eligible-non-codex", Some(&termal), Some(&descriptor)),
        ("ineligible-non-codex", Some(&termal), None),
        ("shared-agent-process", None, None),
    ] {
        let mut command = Command::new(label);
        command.env("CODEX_THREAD_ID", "outer-codex-thread");
        command.env("CODEX_TOOL_CALL_ID", "outer-codex-call");
        apply_agent_process_env(&mut command, termal_arg, engram_arg)
            .expect("agent process env should apply");
        for name in ["CODEX_THREAD_ID", "CODEX_TOOL_CALL_ID"] {
            assert_eq!(
                explicit_env(&command, name),
                Some(None),
                "{label}: inherited `{name}` must be explicitly removed on agent spawn"
            );
        }
    }

    // Project settings must reject provider-owned Codex launch names and filter
    // any already-persisted stale entries before applying to spawned processes.
    for stale_name in ["CODEX_THREAD_ID", "codex_tool_call_id"] {
        let invalid = ProjectEnvironment(BTreeMap::from([(
            stale_name.to_owned(),
            "stale-setting".to_owned(),
        )]));
        assert!(
            invalid.validate().is_err(),
            "project environment must reject `{stale_name}`"
        );
        assert!(
            invalid.runtime_selection().is_empty(),
            "runtime_selection must filter stale `{stale_name}`"
        );
    }

    // Exercise the real ACP (Gemini) runtime spawn path with an inspector to
    // prove non-Codex ACP spawns scrub inherited and stale-project Codex env vars.
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("acp-codex-scrub");
    let mut state = test_app_state();
    state.agent_runtime_spawning_enabled = true;
    let stale_project_env = AppliedProjectEnvironment {
        values: ProjectEnvironment(BTreeMap::from([
            (
                "CODEX_THREAD_ID".to_owned(),
                "stale-project-thread".to_owned(),
            ),
            (
                "CODEX_TOOL_CALL_ID".to_owned(),
                "stale-project-call".to_owned(),
            ),
            ("ALLOWED_PROJECT_VAR".to_owned(), "kept".to_owned()),
        ])),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    TEST_DEDICATED_COMMAND.with(|slot| {
        let mut fake = Command::new("fake-acp-agent");
        fake.env("CODEX_THREAD_ID", "outer-codex-thread");
        fake.env("CODEX_TOOL_CALL_ID", "outer-codex-call");
        *slot.borrow_mut() = Some(fake);
    });
    TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |command| {
            let envs: BTreeMap<String, Option<String>> = command
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .collect();
            let _ = tx.send(envs);
            bail!("fixture stopped before ACP process launch")
        }));
    });
    let spawn_result = crate::acp::spawn_acp_runtime_with_environment(
        state,
        "session-gemini-scrub".to_owned(),
        root.path().to_string_lossy().into_owned(),
        AcpAgent::Gemini,
        None,
        None,
        &stale_project_env,
        false,
        None,
    );
    TEST_DEDICATED_COMMAND.with(|slot| slot.borrow_mut().take());
    TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| slot.borrow_mut().take());
    assert!(spawn_result.is_err());
    let envs = rx
        .try_recv()
        .expect("ACP spawn must reach the command inspector");
    for name in ["CODEX_THREAD_ID", "CODEX_TOOL_CALL_ID"] {
        assert_eq!(
            envs.get(name),
            Some(&None),
            "ACP spawn must explicitly remove inherited/stale `{name}`"
        );
    }
    assert_eq!(
        envs.get("ALLOWED_PROJECT_VAR"),
        Some(&Some("kept".to_owned())),
        "unrelated project environment values must still apply"
    );
}

#[tokio::test]
async fn non_codex_selected_launch_admission_accepts_scrubbed_env_and_refuses_codex_headers() {
    let state = test_app_state();
    for agent in [Agent::Claude, Agent::Gemini] {
        let session_id = {
            let mut inner = state.inner.lock().unwrap();
            let session = inner
                .create_session(agent, None, state.default_workdir.clone(), None, None)
                .session
                .id;
            let index = inner.find_session_index(&session).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
            session
        };
        assert!(
            state
                .codex_selected_launch_for_process(&session_id, "mailbox-message-1", None)
                .await
                .expect("scrubbed non-Codex launch omits Codex headers")
                .is_none()
        );
        let forged = state
            .codex_selected_launch_for_process(
                &session_id,
                "mailbox-message-1",
                Some((
                    "outer-codex-thread".to_owned(),
                    "outer-codex-call".to_owned(),
                )),
            )
            .await
            .expect_err("forged Codex headers on non-Codex session must fail closed");
        assert_eq!(forged.status, StatusCode::CONFLICT);
        assert!(
            forged
                .message
                .contains("Codex launch headers require a Codex session"),
            "{}",
            forged.message
        );
    }

    // Codex sessions continue to fail closed when selected or startup launches
    // lack valid original Codex thread/call admission.
    let codex_session = {
        let mut inner = state.inner.lock().unwrap();
        let session = inner
            .create_session(
                Agent::Codex,
                None,
                state.default_workdir.clone(),
                None,
                None,
            )
            .session
            .id;
        let index = inner.find_session_index(&session).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
        session
    };
    let codex_err = state
        .codex_selected_launch_for_process(
            &codex_session,
            "mailbox-message-1",
            Some(("wrong-thread".to_owned(), "wrong-call".to_owned())),
        )
        .await
        .expect_err("Codex session without matching runtime/call must fail closed");
    assert_eq!(codex_err.status, StatusCode::CONFLICT);
}

#[test]
fn claude_control_failure_terminates_the_child_and_preserves_the_waiter_reason() {
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let error_override = Arc::new(Mutex::new(None));
    let detail = "failed to handle Claude control request: unattended question loop";

    terminate_claude_runtime_after_control_failure(
        &process,
        #[cfg(windows)]
        None,
        &error_override,
        detail,
    )
    .expect("the reader failure should terminate the Claude child");
    process
        .wait()
        .expect("the terminated Claude child should be reapable");
    assert_eq!(
        error_override
            .lock()
            .expect("Claude runtime-exit override mutex poisoned")
            .take()
            .as_deref(),
        Some(detail)
    );
}

#[test]
fn claude_waiter_collects_the_reader_failure_after_the_reader_finishes() {
    let error_override = Arc::new(Mutex::new(None));
    let reader_error_override = error_override.clone();
    let detail = "failed to handle Claude control request: recorder unavailable";
    let reader = std::thread::spawn(move || {
        *reader_error_override
            .lock()
            .expect("Claude runtime-exit override mutex poisoned") = Some(detail.to_owned());
    });

    assert_eq!(
        take_claude_runtime_exit_error_after_reader(reader, &error_override).as_deref(),
        Some(detail)
    );
}

#[test]
fn private_claude_mcp_config_file_is_exclusive_owner_only_and_removed_on_drop() {
    let temp = TestTempRoot::create("termal-claude-mcp-config-file");
    let dir = temp.path().join("delegations").join("mcp");
    let contents = r#"{"mcpServers":{"engram":{"env":{"ENGRAM_WORK_AUTHORITY_GRANT":"operator-secret-grant"}}}}"#;

    let guard = write_private_claude_mcp_config(&dir, "runtime-a", contents)
        .expect("the private MCP configuration should be written");
    assert_eq!(guard.path, dir.join("claude-mcp-runtime-a.json"));
    assert_eq!(
        fs::read_to_string(&guard.path).expect("the file should be readable"),
        contents
    );
    // Exclusive creation: a second file for the same runtime id must fail
    // instead of silently overwriting or truncating.
    assert!(write_private_claude_mcp_config(&dir, "runtime-a", "{}").is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&guard.path)
            .expect("metadata should be readable")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // The path handed to Claude's argv never carries the secret itself.
    assert!(
        !guard
            .path
            .to_string_lossy()
            .contains("operator-secret-grant")
    );

    let path = guard.path.clone();
    drop(guard);
    assert!(!path.exists(), "dropping the guard must remove the file");
}

#[test]
fn private_claude_mcp_config_write_refuses_a_symlinked_directory() {
    #[cfg(unix)]
    {
        let temp = TestTempRoot::create("termal-claude-mcp-config-symlink");
        let real = temp.path().join("elsewhere");
        fs::create_dir_all(&real).expect("real directory should exist");
        let link = temp.path().join("mcp");
        std::os::unix::fs::symlink(&real, &link).expect("symlink should be created");
        assert!(write_private_claude_mcp_config(&link, "runtime-b", "{}").is_err());
        assert!(
            fs::read_dir(&real)
                .expect("real directory should be listable")
                .next()
                .is_none()
        );
    }
}

#[test]
fn claude_mcp_config_dir_stays_beside_the_persistence_root_not_under_home() {
    let temp = TestTempRoot::create("termal-claude-mcp-config-dir");
    let persistence_path = temp.path().join("state").join("termal.sqlite");
    let dir = claude_mcp_config_dir(&persistence_path);
    assert_eq!(
        dir,
        temp.path().join("state").join("delegations").join("mcp")
    );
    for home in [std::env::var_os("HOME"), std::env::var_os("USERPROFILE")]
        .into_iter()
        .flatten()
    {
        let home = PathBuf::from(home).join(".termal");
        assert!(
            !dir.starts_with(&home),
            "test persistence roots must never resolve into the operator's real data tree"
        );
    }
}

#[test]
fn private_claude_mcp_config_is_released_on_first_valid_stdout_line() {
    let temp = TestTempRoot::create("termal-claude-mcp-config-release");
    let dir = temp.path().join("delegations").join("mcp");
    let guard = write_private_claude_mcp_config(&dir, "runtime-c", "{}")
        .expect("the private MCP configuration should be written");
    let path = guard.path.clone();
    let mut slot = Some(guard);

    release_private_claude_mcp_config(&mut slot);
    assert!(slot.is_none());
    assert!(
        !path.exists(),
        "the first valid stdout line must remove the secret file"
    );
    // Idempotent: later lines and the exit fallback find nothing to do.
    release_private_claude_mcp_config(&mut slot);
    assert!(!path.exists());
}

#[test]
fn lightweight_test_state_rejects_direct_shared_codex_runtime_spawning() {
    let state = test_app_state();
    let result = spawn_shared_codex_runtime(
        state,
        SharedCodexProfile::Default,
        CodexServerOwnership::Shared,
    );

    let err = match result {
        Ok(_) => panic!("lightweight test state must not start a real Codex runtime"),
        Err(err) => err,
    };
    assert_eq!(
        err.to_string(),
        "agent runtime spawning is disabled for this AppState"
    );
}

#[test]
fn lightweight_test_state_rejects_direct_acp_runtime_spawning() {
    let state = test_app_state();
    let result = spawn_acp_runtime(
        state,
        "session-no-real-acp".to_owned(),
        "/tmp".to_owned(),
        AcpAgent::Cursor,
        None,
        None,
    );

    let err = match result {
        Ok(_) => panic!("lightweight test state must not start a real ACP runtime"),
        Err(err) => err,
    };
    assert_eq!(
        err.to_string(),
        "agent runtime spawning is disabled for this AppState"
    );
}

// pins that a kill still commits to disk when the shared codex
// `turn/interrupt` jsonrpc send fails (input channel dropped):
// the session is removed from the live snapshot, from the reloaded
// persisted state, and from the shared runtime's session and
// thread maps. guards against zombies surviving a failed rpc.
#[test]
fn killing_session_persists_removal_even_when_shared_codex_interrupt_fails() {
    let state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let session_id = test_session_id(&state, Agent::Codex);
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    let shared_runtime = SharedCodexRuntime {
        runtime_id: "runtime-1".to_owned(),
        input_tx: input_tx.clone(),
        process: process.clone(),
        sessions: SharedCodexSessions::new(),
        thread_sessions: Arc::new(Mutex::new(HashMap::new())),
        stdout_activity: Arc::new(Mutex::new(std::time::Instant::now())),
        owner: None,
    };
    drop(input_rx);

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("test session should exist");
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: "runtime-1".to_owned(),
            input_tx,
            process: process.clone(),
            shared_session: Some(SharedCodexSessionHandle {
                runtime: shared_runtime.clone(),
                session_id: session_id.clone(),
            }),
        });
        inner.sessions[index].session.status = SessionStatus::Active;
    }

    shared_runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .insert(
            session_id.clone(),
            SharedCodexSessionState {
                thread_id: Some("thread-1".to_owned()),
                turn_id: Some("turn-1".to_owned()),
                ..SharedCodexSessionState::default()
            },
        );
    shared_runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert("thread-1".to_owned(), session_id.clone());

    let killed = state.kill_session(&session_id).unwrap();
    assert!(
        killed
            .sessions
            .iter()
            .all(|session| session.id != session_id)
    );

    let reloaded_inner = load_state(state.persistence_path.as_path())
        .unwrap()
        .expect("persisted state should exist");
    assert!(
        reloaded_inner
            .sessions
            .iter()
            .all(|record| record.session.id != session_id)
    );
    assert!(
        wait_for_shared_child_exit_timeout(
            &process,
            Duration::from_millis(50),
            "shared Codex runtime"
        )
        .unwrap()
        .is_none()
    );
    assert!(
        !shared_runtime
            .sessions
            .lock()
            .expect("shared Codex session mutex poisoned")
            .contains_key(&session_id)
    );
    assert!(
        !shared_runtime
            .thread_sessions
            .lock()
            .expect("shared Codex thread mutex poisoned")
            .contains_key("thread-1")
    );

    process.kill().unwrap();
    process.wait().unwrap();
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// pins the http contract: `POST /api/sessions/{id}/kill` returns
// 200 OK with a session-free `StateResponse` even when the shared
// codex interrupt rpc fails. guards against surfacing a spurious
// 5xx to the client over a best-effort interrupt.
#[tokio::test]
async fn kill_session_route_returns_ok_when_shared_codex_interrupt_fails() {
    let state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let session_id = test_session_id(&state, Agent::Codex);
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    let shared_runtime = SharedCodexRuntime {
        runtime_id: "runtime-route".to_owned(),
        input_tx: input_tx.clone(),
        process: process.clone(),
        sessions: SharedCodexSessions::new(),
        thread_sessions: Arc::new(Mutex::new(HashMap::new())),
        stdout_activity: Arc::new(Mutex::new(std::time::Instant::now())),
        owner: None,
    };
    drop(input_rx);

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("test session should exist");
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: "runtime-route".to_owned(),
            input_tx,
            process: process.clone(),
            shared_session: Some(SharedCodexSessionHandle {
                runtime: shared_runtime.clone(),
                session_id: session_id.clone(),
            }),
        });
        inner.sessions[index].session.status = SessionStatus::Active;
    }

    shared_runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .insert(
            session_id.clone(),
            SharedCodexSessionState {
                thread_id: Some("thread-route".to_owned()),
                turn_id: Some("turn-route".to_owned()),
                ..SharedCodexSessionState::default()
            },
        );
    shared_runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert("thread-route".to_owned(), session_id.clone());

    let app = app_router(state.clone());
    let (status, response): (StatusCode, StateResponse) = request_json(
        &app,
        Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{session_id}/kill"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        response
            .sessions
            .iter()
            .all(|session| session.id != session_id)
    );
    assert!(
        wait_for_shared_child_exit_timeout(
            &process,
            Duration::from_millis(50),
            "shared Codex runtime"
        )
        .unwrap()
        .is_none()
    );

    process.kill().unwrap();
    process.wait().unwrap();
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn stop_fence_observer_drop_releases_a_claimed_worker() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let gate = install_test_stop_fence_gate(&state, &session_id);
    let (done_tx, done_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        wait_at_test_stop_fence_gate(&state, &session_id);
        done_tx
            .send(())
            .expect("completion observer should remain alive");
    });
    gate.wait_until_claimed();
    assert!(
        done_rx.try_recv().is_err(),
        "worker must remain gated until observer release"
    );
    drop(gate);
    super::phase_sync::receive(&done_rx, "dropped Stop observer releases claimed worker");
    worker
        .join()
        .expect("canceled fixture worker should not panic");
}

#[test]
fn stop_fence_observer_drop_removes_an_unclaimed_registration() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let gate = install_test_stop_fence_gate(&state, &session_id);
    let key = gate.key.clone();
    drop(gate);
    assert!(!TEST_STOP_FENCE_GATES.lock().unwrap().contains_key(&key));
    wait_at_test_stop_fence_gate(&state, &session_id);
}

// Pins the public Stop contract: the route persists an explicit Stopping
// state and returns before the runtime's shutdown gate opens, a repeated Stop
// is idempotent, and the claimed worker finishes the old synchronous cleanup
// after the response is already in the caller's hands.
#[tokio::test]
async fn stop_session_route_returns_stopping_immediately_and_finishes_in_background() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let (input_tx, _input_rx) = mpsc::channel();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("Claude session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("Claude session index should be valid");
        record.runtime = SessionRuntime::Claude(ClaudeRuntimeHandle {
            runtime_id: "claude-async-stop-route".to_owned(),
            input_tx,
            #[cfg(windows)]
            process_tree: None,
            process: process.clone(),
        });
        record.session.status = SessionStatus::Active;
        record.session.preview = "Streaming reply...".to_owned();
    }

    let gate = install_test_stop_fence_gate(&state, &session_id);
    let mut events = state.subscribe_events();
    let app = app_router(state.clone());
    let (status, response): (StatusCode, StateResponse) = tokio::time::timeout(
        super::phase_sync::DEADLOCK_GUARD,
        request_json(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/stop"))
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("Stop response must precede release of the finalizer gate");

    assert_eq!(status, StatusCode::OK);
    let stopping = response
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("stopping session should remain visible");
    assert_eq!(stopping.status, SessionStatus::Stopping);
    assert_eq!(stopping.preview, SESSION_STOPPING_MESSAGE);
    super::phase_sync::receive(
        &gate.claimed_rx,
        "Stop finalizer claimed, release still withheld",
    );

    let (second_status, second_response): (StatusCode, StateResponse) = tokio::time::timeout(
        super::phase_sync::DEADLOCK_GUARD,
        request_json(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{session_id}/stop"))
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("repeated Stop must return while the same finalizer remains gated");
    assert_eq!(second_status, StatusCode::OK);
    assert_eq!(
        second_response
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .expect("idempotent Stop should retain the session")
            .status,
        SessionStatus::Stopping
    );

    gate.release();
    tokio::time::timeout(super::phase_sync::DEADLOCK_GUARD, async {
        loop {
            let status = state
                .snapshot()
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .expect("session should survive Stop")
                .status;
            if status != SessionStatus::Stopping {
                assert_eq!(status, SessionStatus::Idle);
                break;
            }
            events
                .recv()
                .await
                .expect("Stop completion event stream should remain connected");
        }
    })
    .await
    .expect("released Stop finalizer did not publish terminal state");
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .find_session_index(&session_id)
        .and_then(|index| inner.sessions.get(index))
        .expect("stopped session should remain");
    assert!(!record.runtime_stop_in_progress);
    assert!(matches!(record.runtime, SessionRuntime::None));
    assert_eq!(record.session.preview, SESSION_STOPPED_BY_USER_MESSAGE);
    drop(inner);

    process.wait().unwrap();
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// A background interrupt failure cannot be returned through the already
// completed HTTP response. It must therefore settle the persisted Stopping
// state to Error and leave an actionable transcript notice.
#[tokio::test]
async fn asynchronous_stop_surfaces_runtime_interrupt_failure_on_the_session() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let (input_tx, _input_rx) = mpsc::channel();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("Claude session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("Claude session index should be valid");
        record.runtime = SessionRuntime::Claude(ClaudeRuntimeHandle {
            runtime_id: "claude-async-stop-failure".to_owned(),
            input_tx,
            #[cfg(windows)]
            process_tree: None,
            process: process.clone(),
        });
        record.session.status = SessionStatus::Active;
    }

    let failure_guard = force_test_kill_child_process_failure(&process, "Claude");
    let mut events = state.subscribe_events();
    let response = state
        .request_stop_session(&session_id)
        .expect("Stop should return its Stopping snapshot");
    assert_eq!(
        response
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .expect("session should remain")
            .status,
        SessionStatus::Stopping
    );

    tokio::time::timeout(phase_sync::DEADLOCK_GUARD, async {
        loop {
            let status = state
                .snapshot()
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .expect("session should remain")
                .status;
            if status != SessionStatus::Stopping {
                assert_eq!(status, SessionStatus::Error);
                break;
            }
            events
                .recv()
                .await
                .expect("Stop failure publication should remain connected");
        }
    })
    .await
    .expect("Stop did not publish its background interrupt failure");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .find_session_index(&session_id)
        .and_then(|index| inner.sessions.get(index))
        .expect("failed Stop session should remain");
    assert!(!record.runtime_stop_in_progress);
    assert!(
        record
            .session
            .preview
            .contains("Stop failed in the background")
    );
    assert!(record.session.messages.iter().any(|message| matches!(
        message,
        Message::Text { text, .. }
            if text.contains("Stop failed in the background")
                && text.contains("failed to stop session")
    )));
    drop(inner);

    drop(failure_guard);
    process.kill().unwrap();
    process.wait().unwrap();
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// pins multi-tenant isolation for a shared codex runtime: killing
// one session with a failing interrupt leaves siblings on the same
// runtime intact — their runtime handle, status, shared session
// entry, and thread mapping all survive, and the shared process
// is not torn down. guards against a failed rpc cascading into
// collateral resets.
#[test]
fn killing_shared_codex_session_does_not_reset_other_shared_sessions_when_interrupt_fails() {
    let state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let first_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Codex),
            name: Some("Codex Two".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: None,
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: None,
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .unwrap();
    let second_session_id = created.session_id;
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let (input_tx, input_rx) = mpsc::channel();
    let shared_runtime = SharedCodexRuntime {
        runtime_id: "runtime-shared".to_owned(),
        input_tx: input_tx.clone(),
        process: process.clone(),
        sessions: SharedCodexSessions::new(),
        thread_sessions: Arc::new(Mutex::new(HashMap::new())),
        stdout_activity: Arc::new(Mutex::new(std::time::Instant::now())),
        owner: None,
    };
    drop(input_rx);

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        for session_id in [&first_session_id, &second_session_id] {
            let index = inner
                .find_session_index(session_id)
                .expect("test session should exist");
            inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
                runtime_id: "runtime-shared".to_owned(),
                input_tx: input_tx.clone(),
                process: process.clone(),
                shared_session: Some(SharedCodexSessionHandle {
                    runtime: shared_runtime.clone(),
                    session_id: session_id.to_string(),
                }),
            });
            inner.sessions[index].session.status = SessionStatus::Active;
        }
    }

    shared_runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .extend([
            (
                first_session_id.clone(),
                SharedCodexSessionState {
                    thread_id: Some("thread-a".to_owned()),
                    turn_id: Some("turn-a".to_owned()),
                    ..SharedCodexSessionState::default()
                },
            ),
            (
                second_session_id.clone(),
                SharedCodexSessionState {
                    thread_id: Some("thread-b".to_owned()),
                    turn_id: Some("turn-b".to_owned()),
                    ..SharedCodexSessionState::default()
                },
            ),
        ]);
    shared_runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .extend([
            ("thread-a".to_owned(), first_session_id.clone()),
            ("thread-b".to_owned(), second_session_id.clone()),
        ]);

    let killed = state.kill_session(&first_session_id).unwrap();
    assert!(
        killed
            .sessions
            .iter()
            .all(|session| session.id != first_session_id)
    );
    assert!(
        killed
            .sessions
            .iter()
            .any(|session| session.id == second_session_id)
    );

    let inner = state.inner.lock().expect("state mutex poisoned");
    let second_record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == second_session_id)
        .expect("second session should still exist");
    assert!(matches!(second_record.runtime, SessionRuntime::Codex(_)));
    assert_eq!(second_record.session.status, SessionStatus::Active);
    drop(inner);

    let shared_sessions = shared_runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned");
    assert!(!shared_sessions.contains_key(&first_session_id));
    assert!(shared_sessions.contains_key(&second_session_id));
    drop(shared_sessions);
    let thread_sessions = shared_runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned");
    assert!(!thread_sessions.contains_key("thread-a"));
    assert_eq!(
        thread_sessions.get("thread-b").map(String::as_str),
        Some(second_session_id.as_str())
    );
    drop(thread_sessions);
    assert!(
        wait_for_shared_child_exit_timeout(
            &process,
            Duration::from_millis(50),
            "shared Codex runtime"
        )
        .unwrap()
        .is_none()
    );

    process.kill().unwrap();
    process.wait().unwrap();
    let _ = fs::remove_file(state.persistence_path.as_path());
}

// pins the rediscovery ignore list for local codex sessions:
// killing a session with an external thread id adds that id to
// `ignored_discovered_codex_thread_ids`, and a subsequent
// `import_discovered_codex_threads` with the same thread will not
// resurrect it. guards against killed sessions silently returning
// after a restart.
#[test]
fn killing_local_codex_session_prevents_rediscovery_after_restart() {
    let state = test_app_state();
    state.select_test_scripted_engram_budget_clock();
    let session_id = test_session_id(&state, Agent::Codex);
    state
        .set_external_session_id(&session_id, "thread-killed".to_owned())
        .unwrap();

    let killed = state.kill_session(&session_id).unwrap();
    assert!(
        killed
            .sessions
            .iter()
            .all(|session| session.id != session_id)
    );

    let mut reloaded_inner = load_state(state.persistence_path.as_path())
        .unwrap()
        .expect("persisted state should exist");
    assert!(
        reloaded_inner
            .ignored_discovered_codex_thread_ids
            .contains("thread-killed")
    );

    reloaded_inner.import_discovered_codex_threads(
        "/tmp",
        vec![DiscoveredCodexThread {
            approval_policy: Some(CodexApprovalPolicy::Never),
            archived: false,
            cwd: "/tmp".to_owned(),
            id: "thread-killed".to_owned(),
            model: Some("gpt-5-codex".to_owned()),
            reasoning_effort: Some(CodexReasoningEffort::Medium),
            sandbox_mode: Some(CodexSandboxMode::WorkspaceWrite),
            title: "Killed thread".to_owned(),
        }],
    );

    assert!(
        reloaded_inner
            .sessions
            .iter()
            .all(|record| record.external_session_id.as_deref() != Some("thread-killed"))
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}
