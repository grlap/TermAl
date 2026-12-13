//! Reload of a loaded Codex thread before a resume that carries other
//! thread-scoped configuration.
//!
//! Owns which resumes reload, what each refused or interrupted step leaves
//! behind, and the attribution a reloaded thread is resumed with. The setup
//! handshake itself and Engram instruction composition live in sibling modules.

use super::engram_host_adapter::real_fixture_engram_settings;
use super::shared_codex_thread_setup::{
    create_test_engram_codex_session, run_engram_config_continuation_for_test,
};
use super::*;

const THREAD: &str = "thread-loaded";
/// The app-server's refusal to archive a thread that has no live rollout.
const NO_ROLLOUT: &str = "no rollout found for thread id thread-loaded";
/// Its refusal to unarchive a thread that is not archived.
const NOTHING_ARCHIVED: &str = "no archived rollout found for thread id thread-loaded";

/// One session on one app-server, with the test standing in for the writer
/// loop and for the app-server's replies.
struct ReloadWire {
    state: AppState,
    session_id: String,
    runtime: SharedCodexRuntime,
    process: Arc<SharedChild>,
    input_rx: mpsc::Receiver<CodexRuntimeCommand>,
    pending: CodexPendingRequestMap,
    writer: Vec<u8>,
}

impl ReloadWire {
    /// A session of a project that uses Engram.
    fn new(name: &str) -> Self {
        let state = test_app_state();
        let session_id = create_test_engram_codex_session(&state, name);
        Self::attached(state, session_id, name)
    }

    fn attached(state: AppState, session_id: String, name: &str) -> Self {
        let (runtime, input_rx, process) = test_shared_codex_runtime(name);
        install_single_wire_codex_fixture(&state, Some(runtime.clone()));
        let wire = Self {
            state,
            session_id,
            runtime,
            process,
            input_rx,
            pending: Arc::new(Mutex::new(HashMap::new())),
            writer: Vec::new(),
        };
        wire.select("gpt-5.4", CodexReasoningEffort::Medium);
        wire.attach();
        wire
    }

    /// Attaches the session to the app-server, as a dispatch does.
    fn attach(&self) {
        let mut inner = self.state.inner.lock().unwrap();
        let index = inner.find_session_index(&self.session_id).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: self.runtime.runtime_id.clone(),
            input_tx: self.runtime.input_tx.clone(),
            process: self.process.clone(),
            shared_session: Some(SharedCodexSessionHandle {
                runtime: self.runtime.clone(),
                session_id: self.session_id.clone(),
            }),
        });
    }

    /// What a stop does to the app-server's side: the session leaves it and
    /// the thread stays loaded.
    fn detach(&self) {
        SharedCodexSessionHandle {
            runtime: self.runtime.clone(),
            session_id: self.session_id.clone(),
        }
        .detach();
    }

    /// Changes the session's model and reasoning effort through its settings.
    fn select(&self, model: &str, effort: CodexReasoningEffort) {
        self.state
            .update_session_settings(
                &self.session_id,
                UpdateSessionSettingsRequest {
                    kimi_effort: None,
                    gemini_effort: None,
                    opencode_approval_mode: None,
                    kimi_approval_mode: None,
                    kimi_mode: None,
                    name: None,
                    role: None,
                    model: Some(model.to_owned()),
                    sandbox_mode: None,
                    approval_policy: None,
                    reasoning_effort: Some(effort),
                    cursor_mode: None,
                    claude_approval_mode: None,
                    claude_effort: None,
                    gemini_approval_mode: None,
                    opencode_effort: None,
                    opencode_mode: None,
                    codex_fast_mode: None,
                },
            )
            .expect("the Codex model and effort should be accepted");
    }

    /// Hands the writer a prompt for the session, resuming `resume` if given.
    fn prompt(&mut self, resume: Option<&str>) {
        self.run(CodexRuntimeCommand::Prompt {
            session_id: self.session_id.clone(),
            command: CodexPromptCommand {
                active_turn_generation: 0,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: "/tmp".to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: "continue".to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: resume.map(str::to_owned),
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        });
    }

    /// Runs one command the way the app-server's writer loop does.
    fn run(&mut self, command: CodexRuntimeCommand) {
        let Some(command) = shared_codex_command_ready_for_writer(&self.runtime.sessions, command)
        else {
            return;
        };
        match command {
            CodexRuntimeCommand::Prompt {
                session_id,
                command,
            } => handle_shared_codex_prompt_command(
                &mut self.writer,
                &self.pending,
                &self.state,
                &self.runtime.runtime_id,
                &test_missing_shared_codex_home(),
                &self.runtime.sessions,
                &self.runtime.thread_sessions,
                &self.runtime.input_tx,
                None,
                &session_id,
                command,
            )
            .unwrap(),
            command @ CodexRuntimeCommand::StartThreadAfterConfig { .. } => {
                run_engram_config_continuation_for_test(
                    &self.state,
                    &self.runtime,
                    &self.pending,
                    &self.runtime.input_tx,
                    &mut self.writer,
                    command,
                )
            }
            CodexRuntimeCommand::ContinueThreadSetup {
                session_id,
                request_id,
                params,
            } => handle_shared_codex_continue_thread_setup(
                &mut self.writer,
                &self.pending,
                &self.state,
                &self.runtime.runtime_id,
                &self.runtime.sessions,
                &self.runtime.thread_sessions,
                &self.runtime.input_tx,
                None,
                &session_id,
                request_id,
                params,
            )
            .unwrap(),
            CodexRuntimeCommand::UnarchiveThreadForReload {
                session_id,
                request_id,
                archive,
                resume_params,
                load,
            } => handle_shared_codex_unarchive_thread_for_reload(
                &mut self.writer,
                &self.pending,
                &self.state,
                &self.runtime.runtime_id,
                &self.runtime.sessions,
                &self.runtime.input_tx,
                None,
                &session_id,
                request_id,
                archive,
                resume_params,
                load,
            )
            .unwrap(),
            CodexRuntimeCommand::RestoreThreadAfterReload { thread_id } => {
                handle_shared_codex_restore_thread_after_reload(
                    &mut self.writer,
                    &self.pending,
                    &self.runtime.sessions,
                    &self.runtime.input_tx,
                    None,
                    thread_id,
                )
                .unwrap()
            }
            CodexRuntimeCommand::JsonRpcRequest {
                method,
                params,
                timeout,
                response_tx,
                ..
            } => {
                note_shared_codex_thread_request_outside_reload(
                    &self.runtime.sessions,
                    &method,
                    &params,
                );
                start_shared_codex_rpc_command(
                    &mut self.writer,
                    &self.pending,
                    Uuid::new_v4().to_string(),
                    &method,
                    params,
                    timeout,
                    response_tx,
                )
                .unwrap()
            }
            CodexRuntimeCommand::ResumeThreadAfterReload {
                session_id,
                request_id,
                resume_params,
                load,
            } => handle_shared_codex_resume_thread_after_reload(
                &mut self.writer,
                &self.pending,
                &self.state,
                &self.runtime.runtime_id,
                &self.runtime.sessions,
                &self.runtime.thread_sessions,
                &self.runtime.input_tx,
                None,
                &session_id,
                request_id,
                resume_params,
                load,
            )
            .unwrap(),
            CodexRuntimeCommand::RecoverLostThread {
                session_id,
                request_id,
                thread_id,
                detail,
            } => handle_shared_codex_lost_thread_recovery(
                &mut self.writer,
                &self.pending,
                &self.state,
                &self.runtime.runtime_id,
                &test_missing_shared_codex_home(),
                &self.runtime.sessions,
                &self.runtime.thread_sessions,
                &self.runtime.input_tx,
                None,
                &session_id,
                &request_id,
                &thread_id,
                &detail,
            )
            .unwrap(),
            _ => panic!("the writer was handed a command this fixture does not run"),
        }
    }

    /// Every request written to the app-server so far.
    fn requests(&self) -> Vec<Value> {
        std::str::from_utf8(&self.writer)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The methods of the requests written after the first `from`.
    fn methods_after(&self, from: usize) -> Vec<String> {
        self.requests()[from..]
            .iter()
            .map(|request| request["method"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The id of the newest request, which must be `method`.
    fn newest(&self, method: &str) -> String {
        let newest = self.requests().pop().expect("a request should be written");
        assert_eq!(newest["method"], method, "the newest request");
        newest["id"].as_str().unwrap().to_owned()
    }

    /// Answers the newest request, which must be `method` and the only one
    /// outstanding.
    fn answer(&mut self, method: &str, reply: std::result::Result<Value, CodexResponseError>) {
        let id = self.newest(method);
        let mut pending = self.pending.lock().unwrap();
        assert_eq!(pending.len(), 1, "only {method} is outstanding");
        pending.remove(&id).unwrap().send(reply).unwrap();
    }

    /// Answers the newest request, a reload step, and returns once the thread
    /// waiting for that reply has done everything it will do.
    fn answer_and_settle(
        &mut self,
        method: &str,
        reply: std::result::Result<Value, CodexResponseError>,
    ) {
        let waiter_done = register_codex_reply_waiter_done(&self.newest(method));
        self.answer(method, reply);
        recv_within_guard(&waiter_done, "the reload reply waiter should finish")
            .expect("the reload reply waiter should finish");
    }

    /// Runs the command the writer was handed next.
    fn run_next(&mut self, what: &str) {
        let command = recv_within_guard(&self.input_rx, what).expect(what);
        self.run(command);
    }

    /// Answers the newest request and runs the command its reply queues.
    fn answer_and_continue(
        &mut self,
        method: &str,
        reply: std::result::Result<Value, CodexResponseError>,
    ) {
        self.answer(method, reply);
        let command = recv_within_guard(&self.input_rx, "the reply should queue the next step")
            .expect("the reply should queue the next step");
        self.run(command);
    }

    /// Answers the thread setup request `method` and returns once its thread
    /// is bound and the parked prompt is handed back for its turn.
    fn bind(&mut self, method: &str) {
        self.bind_thread(method, THREAD);
    }

    fn bind_thread(&mut self, method: &str, thread: &str) {
        self.answer(method, Ok(json!({ "thread": { "id": thread } })));
        let command = recv_within_guard(&self.input_rx, "the bound thread should take its turn")
            .expect("the bound thread should take its turn");
        let CodexRuntimeCommand::StartTurnAfterSetup { thread_id, .. } = command else {
            panic!("expected the turn of the bound thread");
        };
        assert_eq!(thread_id, thread);
    }

    /// Delivers the app-server's notification that it archived or unarchived
    /// the thread, as its reader does.
    fn notify(&self, method: &str) {
        handle_shared_codex_app_server_message(
            &json!({ "method": method, "params": { "threadId": THREAD } }),
            &self.state,
            &self.runtime.runtime_id,
            &self.pending,
            &self.runtime.sessions,
            &self.runtime.thread_sessions,
            &self.runtime.input_tx,
        )
        .unwrap();
    }

    /// The session as its clients see it.
    fn session(&self) -> Session {
        self.state.get_session(&self.session_id).unwrap().session
    }

    /// Asserts that the session's turn failed and said all of `fragments`.
    fn turn_failed_with(&self, fragments: &[&str]) {
        let session = self.session();
        assert_eq!(session.status, SessionStatus::Error);
        assert!(
            session.messages.iter().any(|message| matches!(
                message,
                Message::Text { text, .. }
                    if fragments.iter().all(|fragment| text.contains(fragment))
            )),
            "the failed turn should mention {fragments:?}"
        );
    }

    /// Answers the config read a thread of a project that uses Engram makes
    /// before its setup request, if that is what is outstanding.
    fn settle_config_read(&mut self) {
        if self.requests().pop().unwrap()["method"] == "config/read" {
            self.answer_and_continue("config/read", Ok(json!({ "config": {} })));
        }
    }

    fn nothing_queued(&self) {
        assert!(matches!(
            self.input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    /// Starts the session's thread on this app-server and returns how many
    /// requests that took.
    fn start_thread(&mut self) -> usize {
        self.prompt(None);
        self.settle_config_read();
        self.bind("thread/start");
        self.requests().len()
    }

    /// Dispatches the session's next turn and hands the writer its prompt.
    fn dispatch_next_turn(&mut self) {
        let session_id = self.session_id.clone();
        self.dispatch_turn_of(&session_id);
    }

    fn dispatch_turn_of(&mut self, session_id: &str) {
        self.queue_turn_of(session_id);
        let prompt = recv_within_guard(&self.input_rx, "the turn should reach the app-server")
            .expect("the turn should reach the app-server");
        assert!(matches!(prompt, CodexRuntimeCommand::Prompt { .. }));
        self.run(prompt);
    }

    /// Dispatches a turn and leaves its prompt in the writer's queue.
    fn queue_turn_of(&self, session_id: &str) {
        dispatch_turn_and_snapshot(
            &self.state,
            session_id,
            SendMessageRequest {
                text: "the next turn".to_owned(),
                expanded_text: None,
                attachments: vec![],
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("the next turn should dispatch");
    }

    /// The actor context a setup request gives the shell and the tracker.
    fn actor_context(request: &Value) -> (String, String) {
        let shell = request
            .pointer("/params/config/shell_environment_policy/set/ENGRAM_ACTOR_CONTEXT")
            .and_then(Value::as_str)
            .expect("the shell should be given an actor context")
            .to_owned();
        let args = request
            .pointer("/params/config/mcp_servers/engram/args")
            .and_then(Value::as_array)
            .expect("the tracker should be given arguments");
        let tracker = args
            .windows(2)
            .find(|pair| pair[0] == "--actor-context")
            .and_then(|pair| pair[1].as_str())
            .expect("the tracker should be given an actor context")
            .to_owned();
        (shell, tracker)
    }

    fn setup_in_flight(&self) -> bool {
        self.runtime
            .sessions
            .lock()
            .unwrap()
            .get(&self.session_id)
            .is_some_and(|session| session.pending_thread_setup.is_some())
    }
}

impl Drop for ReloadWire {
    fn drop(&mut self) {
        self.runtime.sessions.lock().unwrap().clear();
        self.pending.lock().unwrap().clear();
    }
}

fn refused(detail: &str) -> std::result::Result<Value, CodexResponseError> {
    Err(CodexResponseError::JsonRpc(detail.to_owned()))
}

/// The reply a request gets when the app-server does not answer it in time.
fn unanswered(method: &str) -> std::result::Result<Value, CodexResponseError> {
    Err(CodexResponseError::Timeout(format!("{method} timed out")))
}

// The reported case end to end: a live session changes model and effort, and
// the thread its next turn resumes is the same one, now with the new
// attribution in both the shell and the tracker.
#[test]
fn a_model_and_effort_change_reloads_the_loaded_thread_with_the_new_actor_context() {
    let mut wire = ReloadWire::new("reload-after-model-change");
    let started = wire.start_thread();
    let start = wire.requests().pop().unwrap();
    let old = "agent=codex;model=gpt-5.4;reasoning=medium".to_owned();
    assert_eq!(ReloadWire::actor_context(&start), (old.clone(), old));

    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"],
        "the thread is unloaded and restored before the resume that reconfigures it"
    );
    let requests = wire.requests();
    for request in &requests[started..] {
        assert_eq!(request["params"]["threadId"], THREAD);
    }
    let resume = requests.last().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(resume), (new.clone(), new));
    assert_eq!(resume["params"]["model"], "gpt-5.5");
    assert_eq!(
        resume
            .pointer("/params/config/shell_environment_policy/set")
            .and_then(Value::as_object)
            .unwrap(),
        &expected_codex_shell_environment_set(&resume["params"]["config"], &wire.session_id),
        "the resume carries the session's whole owned identity"
    );
    let inner = wire.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&wire.session_id).unwrap()];
    assert_eq!(record.external_session_id.as_deref(), Some(THREAD));
}

// A thread started before its project used Engram: enabling it reaches the
// same thread on the session's next turn, with nothing else restarted.
#[test]
fn enabling_engram_for_the_project_reloads_a_thread_started_without_it() {
    let state = test_app_state();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join("reload-after-engram-enable");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".engram-project"), "fixture-ready\n").unwrap();
    let project = create_test_project(&state, &root, "Engram enabled on a loaded thread");
    let session_id = create_test_project_session(&state, Agent::Codex, &project, &root);
    let mut wire = ReloadWire::attached(state, session_id, "reload-after-engram-enable");
    let started = wire.start_thread();
    let start = wire.requests().pop().unwrap();
    assert!(
        start.pointer("/params/config/mcp_servers/engram").is_none(),
        "the thread starts without the tracker"
    );

    wire.state
        .update_project_engram_settings(&project, real_fixture_engram_settings(&root))
        .unwrap();
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    let resume = wire.requests().pop().unwrap();
    assert_eq!(resume["params"]["threadId"], THREAD);
    let context = "agent=codex;model=gpt-5.4;reasoning=medium".to_owned();
    assert_eq!(
        ReloadWire::actor_context(&resume),
        (context.clone(), context)
    );
    assert_eq!(
        resume
            .pointer("/params/config/shell_environment_policy/set")
            .and_then(Value::as_object)
            .unwrap(),
        &expected_codex_shell_environment_set(&resume["params"]["config"], &wire.session_id),
    );
    let inner = wire.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&wire.session_id).unwrap()];
    assert_eq!(record.external_session_id.as_deref(), Some(THREAD));
}

#[test]
fn an_unchanged_configuration_resumes_the_loaded_thread_without_a_reload() {
    let mut wire = ReloadWire::new("reload-not-needed");
    let started = wire.start_thread();
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(started), ["thread/resume"]);
}

// A resume loads a thread this app-server does not hold, so that resume takes
// its configuration whatever changed since the thread was last used.
#[test]
fn a_thread_this_app_server_never_loaded_resumes_without_a_reload() {
    let mut wire = ReloadWire::new("reload-of-an-unloaded-thread");
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.prompt(Some(THREAD));
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(0), ["thread/resume"]);

    // That resume loaded it, so the next change is reloaded.
    wire.select("gpt-5.4", CodexReasoningEffort::Low);
    wire.detach();
    wire.prompt(Some(THREAD));
    assert_eq!(wire.methods_after(1), ["thread/archive"]);
}

// An earlier reload that stopped half way leaves the thread archived.
// The archive is then refused, and the unarchive is what restores the thread.
#[test]
fn a_refused_archive_still_restores_the_thread_and_reloads_it() {
    let mut wire = ReloadWire::new("reload-archive-refused");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.answer_and_continue("thread/archive", refused(NO_ROLLOUT));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );

    let reloaded = wire.requests().len();
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.bind("thread/resume");
    assert_eq!(
        wire.methods_after(reloaded),
        ["thread/resume"],
        "the thread holds the configuration that reload gave it"
    );
}

// The app-server announces the archive and the unarchive of a reload like any
// other. They are steps of a resume, so the session never shows as archived.
#[test]
fn the_archive_of_a_reload_does_not_show_the_thread_as_archived() {
    let mut wire = ReloadWire::new("reload-notifications");
    wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.notify("thread/archived");
    assert_ne!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );
    wire.notify("thread/unarchived");
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");
    assert_ne!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );

    // Outside a reload the same notification is the thread's state.
    wire.notify("thread/archived");
    assert_eq!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );
}

// A thread archived from elsewhere leaves the app-server's memory, so the
// resume after it is restored takes its configuration without a reload.
#[test]
fn a_thread_archived_outside_a_reload_resumes_without_one() {
    let mut wire = ReloadWire::new("reload-after-an-archive");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.notify("thread/archived");
    wire.notify("thread/unarchived");
    wire.prompt(Some(THREAD));
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(started), ["thread/resume"]);
}

// Nothing told TermAl of the archive: the app-server went away between the
// two requests of a reload, or another client archived the thread.
#[test]
fn a_resume_refused_for_an_archived_thread_shows_the_thread_as_archived() {
    let mut wire = ReloadWire::new("resume-of-an-archived-thread");
    wire.state
        .set_external_session_id(&wire.session_id, THREAD.to_owned())
        .unwrap();
    wire.dispatch_next_turn();
    wire.settle_config_read();
    wire.answer(
        "thread/resume",
        refused(
            "session thread-loaded is archived. Run `codex unarchive thread-loaded` to \
             unarchive it first.",
        ),
    );
    let failed = phase_sync::PollGuard::new();
    while wire.session().status != SessionStatus::Error {
        failed.wait(format_args!("the refused resume should fail its turn"));
    }

    wire.turn_failed_with(&["is archived"]);
    assert_eq!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived),
        "the session can unarchive its thread"
    );
}

// With neither request confirmed nothing shows the thread left memory, and a
// resume could join it with the configuration it already had.
#[test]
fn a_reload_no_request_confirmed_fails_the_turn_without_a_resume() {
    let mut wire = ReloadWire::new("reload-unconfirmed");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", refused("the archive failed"));
    wire.answer_and_settle("thread/unarchive", refused(NOTHING_ARCHIVED));

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive"]
    );
    wire.turn_failed_with(&[
        "the archive failed",
        NOTHING_ARCHIVED,
        "Send the prompt again",
    ]);
    wire.nothing_queued();
    assert!(!wire.setup_in_flight(), "the next prompt may set up again");

    // The reload is still due, and the next prompt tries it again.
    let failed = wire.requests().len();
    wire.dispatch_next_turn();
    assert_eq!(wire.methods_after(failed), ["thread/archive"]);
}

// The thread store held the thread neither live nor archived when the two
// requests asked. The resume is what shows it lost, and the prompt then gets a
// fresh thread, as the resume of a lost thread does.
#[test]
fn a_reload_of_a_thread_the_store_lost_starts_a_fresh_thread() {
    let mut wire = ReloadWire::new("reload-of-a-lost-thread");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", refused(NO_ROLLOUT));
    wire.answer_and_continue("thread/unarchive", refused(NOTHING_ARCHIVED));
    wire.answer_and_continue("thread/resume", refused(NO_ROLLOUT));
    wire.settle_config_read();

    let methods = wire.methods_after(started);
    assert_eq!(
        methods[..3],
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    assert_eq!(methods.last().unwrap(), "thread/start");
    let session = wire.session();
    assert_eq!(session.external_session_id, None);
    assert_eq!(session.status, SessionStatus::Active);
    let transcript = serde_json::to_string(&session.messages).unwrap();
    assert!(transcript.contains("Recovered unreadable Codex thread"));
    assert!(transcript.contains("the next turn"));
    let start = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&start), (new.clone(), new));
    wire.bind_thread("thread/start", "thread-fresh");
}

#[test]
fn a_thread_the_reload_cannot_restore_fails_the_turn_and_the_next_prompt_restores_it() {
    let mut wire = ReloadWire::new("reload-restore-failed");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.notify("thread/archived");
    wire.answer_and_settle(
        "thread/unarchive",
        refused("the rollout could not be moved"),
    );

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive"],
        "a thread that is still archived is not resumed"
    );
    assert!(!wire.setup_in_flight(), "the next prompt may set up again");
    wire.turn_failed_with(&["could not restore it", "the rollout could not be moved"]);

    // The reload left the thread announced archived, so one restore is tried
    // when it settles, and no second one when that fails too.
    wire.run_next("the archived thread should be restored once");
    wire.answer_and_settle(
        "thread/unarchive",
        refused("the rollout could not be moved"),
    );
    wire.nothing_queued();

    // The session takes the prompt that restores its thread.
    let failed = wire.requests().len();
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", refused(NO_ROLLOUT));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");
    assert_eq!(
        wire.methods_after(failed),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    let resume = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&resume), (new.clone(), new));
}

#[test]
fn a_restore_without_a_reply_fails_only_its_own_turn() {
    for archive_answered in [true, false] {
        let mut wire = ReloadWire::new("reload-deadline");
        let started = wire.start_thread();
        wire.select("gpt-5.5", CodexReasoningEffort::High);
        wire.dispatch_next_turn();
        // The request's own deadline must not tear down a quiet app-server.
        *wire.runtime.stdout_activity.lock().unwrap() =
            std::time::Instant::now() - Duration::from_secs(900);
        let archive = if archive_answered {
            Ok(json!({}))
        } else {
            unanswered("thread/archive")
        };
        wire.answer_and_continue("thread/archive", archive);
        wire.answer_and_settle("thread/unarchive", unanswered("thread/unarchive"));

        assert_eq!(
            wire.methods_after(started),
            ["thread/archive", "thread/unarchive"]
        );
        assert!(!wire.setup_in_flight(), "the next prompt may set up again");
        wire.turn_failed_with(&["thread/unarchive timed out"]);
        assert!(wire.state.session_matches_runtime_token(
            &wire.session_id,
            &RuntimeToken::Codex(wire.runtime.runtime_id.clone())
        ));

        // Whatever the unanswered requests did, the next prompt reloads.
        let failed = wire.requests().len();
        wire.dispatch_next_turn();
        assert_eq!(wire.methods_after(failed), ["thread/archive"]);
    }
}

// No reply is not a refusal: the app-server may have archived the thread, and
// the unarchive is what shows that it did.
#[test]
fn an_archive_without_a_reply_still_restores_the_thread_and_reloads_it() {
    let mut wire = ReloadWire::new("reload-archive-unanswered");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", unanswered("thread/archive"));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    let resume = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&resume), (new.clone(), new));
}

// The reload gave up on an archive the app-server had not carried out yet.
// When it does, nothing else would restore the thread until its next prompt.
#[test]
fn an_archive_that_takes_effect_after_its_reload_gave_up_is_undone() {
    let mut wire = ReloadWire::new("reload-late-archive");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", unanswered("thread/archive"));
    wire.answer_and_settle("thread/unarchive", refused(NOTHING_ARCHIVED));

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive"],
        "a thread that may still be loaded as it was is not resumed"
    );
    wire.turn_failed_with(&[
        "thread/archive timed out",
        NOTHING_ARCHIVED,
        "Send the prompt again",
    ]);
    assert!(!wire.setup_in_flight(), "the next prompt may set up again");
    wire.nothing_queued();

    let failed = wire.requests().len();
    wire.notify("thread/archived");
    wire.run_next("the late archive should be undone");
    assert_eq!(wire.methods_after(failed), ["thread/unarchive"]);
    assert_eq!(
        wire.requests().pop().unwrap()["params"],
        json!({ "threadId": THREAD })
    );
    assert_ne!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived),
        "the archive was the reload's, not a change of the thread's state"
    );

    // A compact asked for meanwhile waits for the restore. The restore leaves
    // the thread out of memory, so the compact is answered and not sent.
    let (response_tx, compact_rx) = mpsc::channel();
    wire.run(CodexRuntimeCommand::JsonRpcRequest {
        method: "thread/compact/start".to_owned(),
        params: json!({ "threadId": THREAD }),
        timeout: Duration::from_secs(30),
        response_tx,
        caller_gave_up: Default::default(),
    });
    assert_eq!(wire.methods_after(failed), ["thread/unarchive"]);

    // Restored and out of memory, it takes the next resume's configuration.
    wire.notify("thread/unarchived");
    wire.answer_and_settle("thread/unarchive", Ok(json!({})));
    wire.run_next("the held compact should be handed back to the writer");
    wire.nothing_queued();
    assert_eq!(wire.methods_after(failed), ["thread/unarchive"]);
    match compact_rx.try_recv() {
        Ok(Err(CodexResponseError::JsonRpc(detail))) => assert!(
            detail.contains("has not loaded it yet"),
            "the caller should learn why its compact was not sent: {detail}"
        ),
        other => panic!("the held compact should be answered, got {other:?}"),
    }
    let restored = wire.requests().len();
    wire.dispatch_next_turn();
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(restored), ["thread/resume"]);
    let resume = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&resume), (new.clone(), new));
}

// The resent prompt is in the writer's queue when the late archive is
// announced. Its reload restores the thread. A restore sent beside it would
// leave the reload a thread neither loaded nor archived, to be taken for lost.
#[test]
fn a_prompt_queued_ahead_of_the_restore_of_a_late_archive_keeps_its_thread() {
    let mut wire = ReloadWire::new("reload-restore-behind-a-prompt");
    wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", unanswered("thread/archive"));
    wire.answer_and_settle("thread/unarchive", refused(NOTHING_ARCHIVED));

    let failed = wire.requests().len();
    wire.queue_turn_of(&wire.session_id.clone());
    wire.notify("thread/archived");
    wire.run_next("the resent prompt should reach the writer first");
    wire.run_next("the restore should reach the writer after it");
    assert_eq!(
        wire.methods_after(failed),
        ["thread/archive"],
        "the restore stands down for the reload in flight"
    );

    wire.answer_and_continue("thread/archive", refused(NO_ROLLOUT));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");
    assert_eq!(
        wire.methods_after(failed),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    wire.nothing_queued();
    let session = wire.session();
    assert_eq!(session.external_session_id.as_deref(), Some(THREAD));
    assert!(
        !serde_json::to_string(&session.messages)
            .unwrap()
            .contains("Recovered unreadable Codex thread")
    );
}

// The archive is announced while the reload that gave up on it still holds
// the thread's load. Nothing is sent beside that reload, and the thread it
// leaves archived is restored when it settles.
#[test]
fn an_archive_announced_before_its_failed_reload_settles_is_undone() {
    let mut wire = ReloadWire::new("reload-archive-announced-in-flight");
    wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", unanswered("thread/archive"));
    wire.notify("thread/archived");
    wire.nothing_queued();
    wire.answer_and_settle("thread/unarchive", refused(NOTHING_ARCHIVED));

    let failed = wire.requests().len();
    wire.run_next("the thread the reload left archived should be restored");
    assert_eq!(wire.methods_after(failed), ["thread/unarchive"]);
    wire.answer_and_settle("thread/unarchive", Ok(json!({})));
    wire.nothing_queued();
    assert_ne!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );

    // Restored and out of memory, it takes the next resume's configuration.
    let restored = wire.requests().len();
    wire.dispatch_next_turn();
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(restored), ["thread/resume"]);
}

// A reload that gave up leaves the thread marked. An archive the user asks
// for afterwards is the user's: it shows, and it is not undone as the reload's.
#[test]
fn an_archive_asked_for_after_a_reload_gave_up_is_not_undone() {
    let mut wire = ReloadWire::new("reload-then-a-manual-archive");
    wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", unanswered("thread/archive"));
    wire.answer_and_settle("thread/unarchive", refused(NOTHING_ARCHIVED));

    let failed = wire.requests().len();
    let (response_tx, _response_rx) = mpsc::channel();
    wire.run(CodexRuntimeCommand::JsonRpcRequest {
        method: "thread/archive".to_owned(),
        params: json!({ "threadId": THREAD }),
        timeout: Duration::from_secs(30),
        response_tx,
        caller_gave_up: Default::default(),
    });
    wire.notify("thread/archived");

    wire.nothing_queued();
    assert_eq!(wire.methods_after(failed), ["thread/archive"]);
    assert_eq!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );
}

// The app-server may still load the thread for a resume it did not answer in
// time, with that request's configuration. What it holds is unknown, so the
// next resume reloads the thread and does not join it as it is.
#[test]
fn a_resume_without_a_reply_is_reloaded_by_the_next_one() {
    let mut wire = ReloadWire::new("resume-unanswered");
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.prompt(Some(THREAD));
    assert_eq!(wire.methods_after(0), ["thread/resume"]);

    wire.answer("thread/resume", unanswered("thread/resume"));
    wire.run_next("the waiting prompt should take the thread next");
    assert_eq!(
        wire.methods_after(0),
        ["thread/resume", "thread/archive"],
        "a thread that may be loaded with the old configuration is unloaded first"
    );
}

// A restore that got no reply may still complete. The retry's archive then
// finds the thread archived and its unarchive finds it restored: the same two
// refusals a lost thread gives. The thread is readable, so the retry resumes it.
#[test]
fn a_thread_restored_between_the_two_refusals_is_resumed_not_replaced() {
    let mut wire = ReloadWire::new("reload-refusals-of-a-restored-thread");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    wire.answer_and_continue("thread/archive", refused(NO_ROLLOUT));
    wire.answer_and_continue("thread/unarchive", refused(NOTHING_ARCHIVED));
    wire.bind("thread/resume");

    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    let session = wire.session();
    assert_eq!(session.external_session_id.as_deref(), Some(THREAD));
    assert!(
        !serde_json::to_string(&session.messages)
            .unwrap()
            .contains("Recovered unreadable Codex thread")
    );
    let resume = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&resume), (new.clone(), new));
}

// A stopped reload has archived the thread and not yet restored it when the
// user archives the session's thread. The archive is the user's from there:
// the reload sends no unarchive, whether its reply waiter or the writer is the
// one that would have.
#[test]
fn an_archive_asked_for_while_a_stopped_reload_runs_is_not_undone() {
    for answered_first in [false, true] {
        let mut wire = ReloadWire::new("reload-overtaken-by-an-archive");
        let started = wire.start_thread();
        wire.select("gpt-5.5", CodexReasoningEffort::High);
        wire.detach();
        wire.prompt(Some(THREAD));
        wire.detach();
        let archive = wire.newest("thread/archive");
        let explicit = |wire: &mut ReloadWire| {
            let (response_tx, _response_rx) = mpsc::channel();
            wire.run(CodexRuntimeCommand::JsonRpcRequest {
                method: "thread/archive".to_owned(),
                params: json!({ "threadId": THREAD }),
                timeout: Duration::from_secs(30),
                response_tx,
                caller_gave_up: Default::default(),
            });
        };
        let reply = |wire: &ReloadWire| {
            let sender = wire.pending.lock().unwrap().remove(&archive).unwrap();
            sender.send(Ok(json!({}))).unwrap();
        };
        if answered_first {
            // The reload's next step is queued when the user's archive comes.
            reply(&wire);
            let unarchive =
                recv_within_guard(&wire.input_rx, "the reload should queue its next step")
                    .expect("the reload should queue its next step");
            explicit(&mut wire);
            wire.run(unarchive);
        } else {
            // The reload's archive is still unanswered when it comes.
            let waiter_done = register_codex_reply_waiter_done(&archive);
            explicit(&mut wire);
            reply(&wire);
            recv_within_guard(&waiter_done, "the reload reply waiter should finish")
                .expect("the reload reply waiter should finish");
        }

        wire.nothing_queued();
        assert_eq!(
            wire.methods_after(started),
            ["thread/archive", "thread/archive"],
            "the stopped reload sends no unarchive"
        );
        wire.notify("thread/archived");
        wire.nothing_queued();
        assert_eq!(
            wire.session().codex_thread_state,
            Some(CodexThreadState::Archived)
        );
    }
}

// A stopped resume is refused because the thread was archived then. The
// thread has been restored since and another prompt owns the session, so that
// refusal says nothing of the thread's state now.
#[test]
fn a_stopped_resume_refused_for_an_archived_thread_does_not_show_it_archived() {
    let mut wire = ReloadWire::new("resume-refusal-of-a-stopped-setup");
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.prompt(Some(THREAD));
    assert_eq!(wire.methods_after(0), ["thread/resume"]);

    wire.answer(
        "thread/resume",
        refused(
            "session thread-loaded is archived. Run `codex unarchive thread-loaded` to \
             unarchive it first.",
        ),
    );
    wire.run_next("the waiting prompt should take the thread next");
    assert_eq!(wire.methods_after(0), ["thread/resume", "thread/resume"]);
    assert_ne!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );
}

// A stopped reload is still restoring the thread when the next prompt comes.
// A second reload beside it would find the thread neither loaded nor
// archived, and take it for lost.
#[test]
fn a_prompt_sent_while_a_stopped_reload_restores_the_thread_waits_for_it() {
    let mut wire = ReloadWire::new("reload-beside-a-reload");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.prompt(Some(THREAD));
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive"],
        "the second prompt sends nothing while the first reload runs"
    );
    assert!(wire.setup_in_flight(), "the second prompt keeps its setup");

    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    // The stopped reload finishes its load for nobody. When that has
    // settled the waiting prompt takes the thread, loaded as it asks.
    wire.answer_and_continue("thread/resume", Ok(json!({ "thread": { "id": THREAD } })));
    wire.bind("thread/resume");

    assert_eq!(
        wire.methods_after(started),
        [
            "thread/archive",
            "thread/unarchive",
            "thread/resume",
            "thread/resume"
        ],
        "loaded with the configuration it asks for, the thread needs no second reload"
    );
    let resume = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&resume), (new.clone(), new));
    let session = wire.session();
    assert_eq!(session.external_session_id.as_deref(), Some(THREAD));
    assert!(
        !serde_json::to_string(&session.messages)
            .unwrap()
            .contains("Recovered unreadable Codex thread")
    );
}

// The app-server is still loading the thread for a prompt that was stopped. A
// resume sent now would join that load and leave the thread as it was loaded.
#[test]
fn a_change_made_while_the_thread_is_loading_is_reloaded_once_it_has_loaded() {
    let mut wire = ReloadWire::new("reload-after-a-load-in-flight");
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.prompt(Some(THREAD));
    assert_eq!(
        wire.methods_after(0),
        ["thread/resume"],
        "the second prompt sends nothing while the thread loads"
    );

    // Loaded for nobody, with the configuration of the stopped prompt.
    wire.answer_and_continue("thread/resume", Ok(json!({ "thread": { "id": THREAD } })));
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind("thread/resume");

    assert_eq!(
        wire.methods_after(0),
        [
            "thread/resume",
            "thread/archive",
            "thread/unarchive",
            "thread/resume"
        ]
    );
    let requests = wire.requests();
    let old = "agent=codex;model=gpt-5.4;reasoning=medium".to_owned();
    assert_eq!(ReloadWire::actor_context(&requests[0]), (old.clone(), old));
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&requests[3]), (new.clone(), new));
}

#[test]
fn a_waiting_prompt_that_was_stopped_sends_nothing_when_its_turn_comes() {
    let mut wire = ReloadWire::new("reload-waiter-stopped");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    // The stopped reload loads the thread for nobody; the stopped prompt
    // that waited for it then sends nothing of its own.
    wire.answer_and_continue("thread/resume", Ok(json!({ "thread": { "id": THREAD } })));

    wire.nothing_queued();
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    assert!(!wire.setup_in_flight());
    let restored = wire.requests().len();
    wire.prompt(Some(THREAD));
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(restored), ["thread/resume"]);
}

// A stop while the archive is unanswered must not leave the thread archived.
#[test]
fn a_stop_before_the_archive_is_answered_still_restores_the_thread() {
    let mut wire = ReloadWire::new("reload-stopped");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));

    // A stop used to leave the thread loaded, and an idle session's compact
    // needs it loaded. The reload finishes the load for nobody: no session
    // is bound and no turn starts.
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    let resume = wire.requests().pop().unwrap();
    let new = "agent=codex;model=gpt-5.5;reasoning=high".to_owned();
    assert_eq!(ReloadWire::actor_context(&resume), (new.clone(), new));
    wire.answer_and_settle("thread/resume", Ok(json!({ "thread": { "id": THREAD } })));
    wire.nothing_queued();
    assert!(!wire.setup_in_flight());

    // Loaded with that configuration, it needs no reload for the same one.
    let loaded = wire.requests().len();
    wire.prompt(Some(THREAD));
    wire.bind("thread/resume");
    assert_eq!(wire.methods_after(loaded), ["thread/resume"]);
}

// The same stop one step later: the archive is answered, and the request
// that restores the thread is still waiting for the writer.
#[test]
fn a_stop_before_the_writer_restores_the_thread_still_restores_it() {
    let mut wire = ReloadWire::new("reload-stopped-before-restore");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.answer("thread/archive", Ok(json!({})));
    let restore = recv_within_guard(&wire.input_rx, "the archive should queue the restore")
        .expect("the archive should queue the restore");
    wire.detach();
    wire.run(restore);
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    // The load for nobody gets no reply: what the thread holds is unknown.
    wire.answer_and_settle("thread/resume", unanswered("thread/resume"));

    wire.nothing_queued();
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    let unknown = wire.requests().len();
    wire.prompt(Some(THREAD));
    assert_eq!(
        wire.methods_after(unknown),
        ["thread/archive"],
        "a thread that may be loaded in an unknown way is unloaded first"
    );
}

// The reload's own turn is still running when another request archives the
// thread (a delegation release). The reload stops there, its turn fails with
// the reason, and the next load of the thread starts clean.
#[test]
fn an_archive_asked_for_during_a_running_reload_fails_that_turn() {
    let mut wire = ReloadWire::new("reload-overtaken-while-current");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.dispatch_next_turn();
    let archive = wire.newest("thread/archive");
    let waiter_done = register_codex_reply_waiter_done(&archive);
    let (response_tx, _response_rx) = mpsc::channel();
    wire.run(CodexRuntimeCommand::JsonRpcRequest {
        method: "thread/archive".to_owned(),
        params: json!({ "threadId": THREAD }),
        timeout: Duration::from_secs(30),
        response_tx,
        caller_gave_up: Default::default(),
    });
    let sender = wire.pending.lock().unwrap().remove(&archive).unwrap();
    sender.send(Ok(json!({}))).unwrap();
    recv_within_guard(&waiter_done, "the reload reply waiter should finish")
        .expect("the reload reply waiter should finish");

    wire.nothing_queued();
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/archive"],
        "the overtaken reload sends no unarchive"
    );
    wire.turn_failed_with(&["another request archived or restored it"]);
    assert!(!wire.setup_in_flight(), "the next prompt may set up again");

    // The takeover ended with that load, and the archive that overtook it
    // shows as the thread's state.
    assert!(!wire.runtime.sessions.thread_taken_over(THREAD));
    wire.notify("thread/archived");
    wire.nothing_queued();
    assert_eq!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );
}

// The refusal of a resume shows the thread archived only for the turn that
// sent it and the thread it named, checked where the state is written.
#[test]
fn an_archived_refusal_marks_only_the_turn_and_thread_it_belongs_to() {
    let wire = ReloadWire::new("archived-stamp-conditions");
    wire.state
        .set_external_session_id(&wire.session_id, THREAD.to_owned())
        .unwrap();
    let token = RuntimeToken::Codex(wire.runtime.runtime_id.clone());
    let generation = {
        let inner = wire.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&wire.session_id).unwrap()].active_turn_generation
    };

    for (thread, turn) in [("another-thread", generation), (THREAD, generation + 1)] {
        wire.state
            .mark_codex_thread_archived_for_turn(&wire.session_id, &token, thread, turn)
            .unwrap();
        assert_ne!(
            wire.session().codex_thread_state,
            Some(CodexThreadState::Archived),
            "{thread} at turn {turn}"
        );
    }
    wire.state
        .mark_codex_thread_archived_for_turn(&wire.session_id, &token, THREAD, generation)
        .unwrap();
    assert_eq!(
        wire.session().codex_thread_state,
        Some(CodexThreadState::Archived)
    );
}

// Compact needs its thread loaded. Asked for right after a stop, while the
// stopped reload is still loading the thread for nobody, it waits for that
// load and is sent when the thread is there.
#[test]
fn a_compact_asked_for_while_a_stopped_reload_loads_the_thread_waits_for_it() {
    let mut wire = ReloadWire::new("compact-after-a-stopped-reload");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));

    let (response_tx, _response_rx) = mpsc::channel();
    wire.run(CodexRuntimeCommand::JsonRpcRequest {
        method: "thread/compact/start".to_owned(),
        params: json!({ "threadId": THREAD }),
        timeout: Duration::from_secs(30),
        response_tx,
        caller_gave_up: Default::default(),
    });
    wire.nothing_queued();
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"],
        "compact is not sent while the thread is still loading"
    );

    wire.answer_and_continue("thread/resume", Ok(json!({ "thread": { "id": THREAD } })));
    assert_eq!(
        wire.methods_after(started),
        [
            "thread/archive",
            "thread/unarchive",
            "thread/resume",
            "thread/compact/start"
        ]
    );
}

// The caller of a compact waits only so long. Once it has stopped waiting,
// its compact is not sent: not from the writer's queue, and not when the load
// it was held for settles. A compact whose caller still waits is untouched.
#[test]
fn a_compact_whose_caller_stopped_waiting_is_never_sent() {
    let mut wire = ReloadWire::new("compact-caller-stopped-waiting");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    let compact = |response_tx, caller_gave_up| CodexRuntimeCommand::JsonRpcRequest {
        method: "thread/compact/start".to_owned(),
        params: json!({ "threadId": THREAD }),
        timeout: Duration::from_secs(30),
        response_tx,
        caller_gave_up,
    };

    // Held for the load, with a caller that keeps waiting.
    let (waiting_tx, waiting_rx) = mpsc::channel();
    wire.run(compact(waiting_tx, Default::default()));

    // A caller with no patience at all gives up while its request is still
    // in the writer's queue. The writer drops it there.
    let impatient = wire.state.perform_codex_json_rpc_request_within(
        &wire.runtime,
        "thread/compact/start",
        json!({ "threadId": THREAD }),
        Duration::from_secs(30),
        Duration::ZERO,
    );
    assert!(matches!(impatient, Err(CodexResponseError::Timeout(_))));
    wire.run_next("the request of the caller that gave up should be queued");

    // Held for the load, and its caller gives up while it is held.
    let (held_tx, _held_rx) = mpsc::channel();
    let gave_up = Arc::new(AtomicBool::new(false));
    wire.run(compact(held_tx, gave_up.clone()));
    gave_up.store(true, Ordering::SeqCst);
    wire.nothing_queued();
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"],
        "no compact is sent while the thread is still loading"
    );

    // The load settles and hands both held compacts back, in order.
    wire.answer_and_continue("thread/resume", Ok(json!({ "thread": { "id": THREAD } })));
    wire.run_next("the second held compact should be handed back");
    wire.nothing_queued();
    assert_eq!(
        wire.methods_after(started),
        [
            "thread/archive",
            "thread/unarchive",
            "thread/resume",
            "thread/compact/start"
        ],
        "only the compact whose caller still waits is sent"
    );
    assert!(
        matches!(waiting_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "the waiting caller is not failed by the others giving up"
    );
}

// A restore leaves its thread out of memory. Until a load of the thread
// begins, a compact for it is answered and not sent, whether it was kept for
// the restore or comes later, and also when the prompt it waited behind was
// stopped and loads nothing. Once a load is in flight, a compact waits for it.
#[test]
fn a_compact_for_a_thread_a_restore_left_unloaded_is_answered_until_a_load_begins() {
    let wire = ReloadWire::new("restore-leaves-the-thread-unloaded");
    let sessions = &wire.runtime.sessions;
    let input_tx = &wire.runtime.input_tx;
    let begin_load = || {
        SharedCodexSessions::begin_thread_load(sessions, input_tx, THREAD, || {
            // Stands for the setup of a prompt that waits for the load.
            CodexRuntimeCommand::JsonRpcNotification {
                method: "a waiting setup".to_owned(),
            }
        })
    };
    let compact = |response_tx| CodexRuntimeCommand::JsonRpcRequest {
        method: "thread/compact/start".to_owned(),
        params: json!({ "threadId": THREAD }),
        timeout: Duration::from_secs(30),
        response_tx,
        caller_gave_up: Default::default(),
    };
    let answered = |rx: &mpsc::Receiver<std::result::Result<Value, CodexResponseError>>| {
        matches!(
            rx.try_recv(),
            Ok(Err(CodexResponseError::JsonRpc(detail))) if detail.contains("has not loaded it yet")
        )
    };

    // The restore, with a prompt's setup and a compact behind it waiting.
    let restore = begin_load().expect("the thread's load should be free");
    assert!(begin_load().is_none(), "the setup waits for the restore");
    let (kept_tx, kept_rx) = mpsc::channel();
    assert!(shared_codex_command_ready_for_writer(sessions, compact(kept_tx)).is_none());
    restore.note_thread_left_unloaded();
    drop(restore);

    // Both go back to the writer, in order. That setup was stopped and loads
    // nothing, so the compact behind it is answered.
    let setup = recv_within_guard(&wire.input_rx, "the setup should be handed back").unwrap();
    assert!(matches!(
        setup,
        CodexRuntimeCommand::JsonRpcNotification { .. }
    ));
    let kept = recv_within_guard(&wire.input_rx, "the compact should be handed back").unwrap();
    assert!(shared_codex_command_ready_for_writer(sessions, kept).is_none());
    assert!(answered(&kept_rx), "the compact kept for the restore");

    // So is a compact asked for later, with no load in flight.
    let (later_tx, later_rx) = mpsc::channel();
    assert!(shared_codex_command_ready_for_writer(sessions, compact(later_tx)).is_none());
    assert!(answered(&later_rx), "a compact asked for after the restore");

    // A prompt's load begins: a compact now waits for it and is sent after.
    let load = begin_load().expect("the thread's load should be free again");
    let (waiting_tx, waiting_rx) = mpsc::channel();
    assert!(shared_codex_command_ready_for_writer(sessions, compact(waiting_tx)).is_none());
    assert!(matches!(
        waiting_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    drop(load);
    let handed_back =
        recv_within_guard(&wire.input_rx, "the compact should be handed back").unwrap();
    assert!(
        matches!(
            shared_codex_command_ready_for_writer(sessions, handed_back),
            Some(CodexRuntimeCommand::JsonRpcRequest { .. })
        ),
        "a loaded thread takes the compact"
    );
}

// A stop can land after the reload decided to resume and before the setup
// sends that resume. The setup then sends nothing and hands the thread's
// load back, so the reload can still load the thread for nobody.
#[test]
fn a_setup_that_lost_its_session_hands_the_thread_load_back() {
    let mut wire = ReloadWire::new("setup-hands-the-load-back");
    let sent = wire.requests().len();
    let load = SharedCodexSessions::begin_thread_load(
        &wire.runtime.sessions,
        &wire.runtime.input_tx,
        THREAD,
        || unreachable!("no other load of the thread is in flight"),
    )
    .expect("the thread's load should be free");
    let params = json!({ "threadId": THREAD });

    let unsent = finish_shared_codex_thread_setup_or_return_load(
        &mut wire.writer,
        &wire.pending,
        &wire.state,
        &wire.runtime.runtime_id,
        &wire.runtime.sessions,
        &wire.runtime.thread_sessions,
        &wire.runtime.input_tx,
        None,
        &wire.session_id,
        "a-setup-that-was-stopped".to_owned(),
        "thread/resume",
        params.clone(),
        Some(load),
    )
    .unwrap();

    let (returned, _load) = unsent.expect("the unsent request and its load should come back");
    assert_eq!(returned, params);
    assert_eq!(wire.requests().len(), sent, "nothing is sent for it");
}

// The two refusals of a lost thread, for a prompt that was stopped: the
// resume for nobody is still tried, and a thread the store really lost is
// simply refused there.
#[test]
fn a_stopped_reload_of_a_lost_thread_tries_the_load_and_leaves_it_there() {
    let mut wire = ReloadWire::new("stopped-reload-of-a-lost-thread");
    let started = wire.start_thread();
    wire.select("gpt-5.5", CodexReasoningEffort::High);
    wire.detach();
    wire.prompt(Some(THREAD));
    wire.detach();
    wire.answer_and_continue("thread/archive", refused(NO_ROLLOUT));
    wire.answer_and_continue("thread/unarchive", refused(NOTHING_ARCHIVED));
    assert_eq!(
        wire.methods_after(started),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    wire.answer_and_settle("thread/resume", refused(NO_ROLLOUT));
    wire.nothing_queued();
    assert_eq!(wire.session().external_session_id.as_deref(), Some(THREAD));
}

// The app-server loads a fork with none of TermAl's configuration, and a
// resume alone would join it that way.
#[test]
fn the_first_turn_of_a_fork_reloads_it_with_the_sessions_configuration() {
    const FORK: &str = "thread-forked";
    let mut wire = ReloadWire::new("reload-of-a-fork");
    wire.start_thread();
    let fork = {
        let state = wire.state.clone();
        let source = wire.session_id.clone();
        std::thread::spawn(move || state.fork_codex_thread(&source).unwrap())
    };
    let CodexRuntimeCommand::JsonRpcRequest {
        method,
        response_tx,
        ..
    } = recv_within_guard(&wire.input_rx, "the fork request should arrive")
        .expect("the fork request should arrive")
    else {
        panic!("expected the fork request");
    };
    assert_eq!(method, "thread/fork");
    response_tx
        .send(Ok(json!({ "thread": { "id": FORK } })))
        .unwrap();
    let fork_session = fork.join().unwrap().session_id;

    let forked = wire.requests().len();
    wire.dispatch_turn_of(&fork_session);
    wire.settle_config_read();
    wire.answer_and_continue("thread/archive", Ok(json!({})));
    wire.answer_and_continue("thread/unarchive", Ok(json!({})));
    wire.bind_thread("thread/resume", FORK);

    let requests = wire.requests();
    let reload: Vec<&Value> = requests[forked..]
        .iter()
        .filter(|request| request["method"] != "config/read")
        .collect();
    assert_eq!(
        reload
            .iter()
            .map(|request| request["method"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["thread/archive", "thread/unarchive", "thread/resume"]
    );
    for request in &reload {
        assert_eq!(request["params"]["threadId"], FORK);
    }
    let context = "agent=codex;model=gpt-5.4;reasoning=medium".to_owned();
    assert_eq!(
        ReloadWire::actor_context(reload[2]),
        (context.clone(), context)
    );
}
