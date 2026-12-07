//! Engram MCP restoration for persisted Gemini ACP sessions after reload.
use super::*;

const GEMINI_SESSION_ID: &str = "gemini-persisted-conv-1";
const FIXTURE_DISABLE_RESUME_ENV: &str = "TERMAL_TEST_ACP_DISABLE_RESUME";
const FIXTURE_REPORT_PATH_ENV: &str = "TERMAL_TEST_ACP_REPORT_PATH";

const ENGRAM_MCP_FIXTURE_SCRIPT: &str = r#"
import readline from "node:readline";

const args = process.argv.slice(2);
if (!args.includes("mcp")) {
  // Advisory background context-nudge probes invoke `engram ... work next`
  // rather than `engram ... mcp`; exit immediately without blocking on stdin.
  process.stdout.write("{}\n");
  process.exit(0);
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
const send = (payload) => process.stdout.write(`${JSON.stringify(payload)}\n`);

rl.on("line", (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let request;
  try {
    request = JSON.parse(trimmed);
  } catch {
    return;
  }
  if (!request || typeof request.method !== "string" || request.id === undefined) {
    return;
  }
  if (request.method === "initialize") {
    send({
      jsonrpc: "2.0",
      id: request.id,
      result: {
        protocolVersion: "2024-11-05",
        capabilities: { tools: {} },
        serverInfo: { name: "engram", version: "test-fixture" },
      },
    });
    return;
  }
  if (request.method === "tools/list") {
    send({
      jsonrpc: "2.0",
      id: request.id,
      result: {
        tools: [
          {
            name: "next",
            description: "Read-only Engram orientation",
            inputSchema: {
              type: "object",
              properties: { peek: { type: "boolean" } },
            },
          },
          {
            name: "show",
            description: "Inspect one Engram item",
            inputSchema: {
              type: "object",
              properties: { work_ref: { type: "string" } },
              required: ["work_ref"],
            },
          },
        ],
      },
    });
    return;
  }
  if (request.method === "tools/call") {
    const name = request.params?.name ?? "";
    const peek = request.params?.arguments?.peek === true;
    if (name === "next" && peek) {
      const payload = {
        peek: true,
        cliArgs: args,
        env: {
          ENGRAM_HOME: process.env.ENGRAM_HOME ?? null,
          ENGRAM_ACTOR_ID: process.env.ENGRAM_ACTOR_ID ?? null,
          ENGRAM_ACTOR_CONTEXT: process.env.ENGRAM_ACTOR_CONTEXT ?? null,
          ENGRAM_SESSION_ID: process.env.ENGRAM_SESSION_ID ?? null,
        },
      };
      send({
        jsonrpc: "2.0",
        id: request.id,
        result: {
          content: [{ type: "text", text: JSON.stringify(payload) }],
          isError: false,
        },
      });
    } else {
      send({
        jsonrpc: "2.0",
        id: request.id,
        error: { code: -32602, message: `unexpected tool call: ${name}` },
      });
    }
    return;
  }
  send({ jsonrpc: "2.0", id: request.id, result: {} });
});
"#;

const ACP_GEMINI_RESUME_FIXTURE_SCRIPT: &str = r#"
import fs from "node:fs";
import readline from "node:readline";
import { spawn } from "node:child_process";

const disableResume = process.env.TERMAL_TEST_ACP_DISABLE_RESUME === "1";
const reportPath = process.env.TERMAL_TEST_ACP_REPORT_PATH || null;

const send = (payload) => process.stdout.write(`${JSON.stringify(payload)}\n`);

function quoteWindowsCmdArg(arg) {
  const escaped = String(arg)
    .replace(/(\\*)"/g, '$1$1\\"')
    .replace(/(\\+)$/, "$1$1");
  return `"${escaped}"`;
}

async function probeEngramMcp(entry) {
  const env = { ...process.env };
  if (Array.isArray(entry.env)) {
    for (const pair of entry.env) {
      if (pair && typeof pair.name === "string" && typeof pair.value === "string") {
        env[pair.name] = pair.value;
      }
    }
  }
  const isWindowsBatch =
    process.platform === "win32" && /\.(cmd|bat)$/i.test(entry.command || "");
  const child = isWindowsBatch
    ? spawn(
        process.env.ComSpec || "cmd.exe",
        [
          "/d",
          "/s",
          "/c",
          `"${[entry.command, ...(entry.args || [])].map(quoteWindowsCmdArg).join(" ")}"`,
        ],
        {
          env,
          stdio: ["pipe", "pipe", "pipe"],
          windowsVerbatimArguments: true,
        },
      )
    : spawn(entry.command, [...(entry.args || [])], {
        env,
        stdio: ["pipe", "pipe", "pipe"],
      });
  const childRl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
  const lineQueue = [];
  const lineWaiters = [];
  childRl.on("line", (line) => {
    const trimmed = line.trim();
    if (!trimmed) return;
    let parsed;
    try {
      parsed = JSON.parse(trimmed);
    } catch {
      return;
    }
    if (lineWaiters.length > 0) {
      lineWaiters.shift()(parsed);
    } else {
      lineQueue.push(parsed);
    }
  });
  const nextReply = () =>
    lineQueue.length > 0
      ? Promise.resolve(lineQueue.shift())
      : new Promise((resolve, reject) => {
          const onExit = (code) => {
            child.off("error", onError);
            reject(new Error(`engram MCP exited early with code ${code}`));
          };
          const onError = (err) => {
            child.off("exit", onExit);
            reject(err);
          };
          child.once("exit", onExit);
          child.once("error", onError);
          lineWaiters.push((value) => {
            child.off("exit", onExit);
            child.off("error", onError);
            resolve(value);
          });
        });
  const writeRpc = (msg) => child.stdin.write(`${JSON.stringify(msg)}\n`);

  writeRpc({
    jsonrpc: "2.0",
    id: 1,
    method: "initialize",
    params: {
      protocolVersion: "2024-11-05",
      capabilities: {},
      clientInfo: { name: "acp-gemini-resume-fixture", version: "0.1.0" },
    },
  });
  const initReply = await nextReply();
  if (initReply.id !== 1) {
    throw new Error(`unexpected initialize reply: ${JSON.stringify(initReply)}`);
  }

  writeRpc({ jsonrpc: "2.0", method: "notifications/initialized", params: {} });
  writeRpc({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} });
  const listReply = await nextReply();
  const tools = (listReply?.result?.tools || []).map((t) => t.name);

  writeRpc({
    jsonrpc: "2.0",
    id: 3,
    method: "tools/call",
    params: { name: "next", arguments: { peek: true } },
  });
  const callReply = await nextReply();
  const text = callReply?.result?.content?.[0]?.text;
  const nextCall = JSON.parse(text);

  child.stdin.end();
  if (child.exitCode === null && child.signalCode === null) {
    await new Promise((resolve) => child.once("exit", resolve));
  }
  return { tools, nextCall };
}

let setupReport = null;
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let chain = Promise.resolve();
rl.on("close", () => {
  chain.finally(() => process.exit(0));
});

rl.on("line", (line) => {
  chain = chain.then(async () => {
    const trimmed = line.trim();
    if (!trimmed) return;
    let request;
    try {
      request = JSON.parse(trimmed);
    } catch {
      return;
    }
    if (!request || typeof request.method !== "string" || request.id === undefined) {
      return;
    }
    if (request.method === "initialize") {
      const agentCapabilities = disableResume
        ? { loadSession: true }
        : { loadSession: true, sessionCapabilities: { resume: {} } };
      send({
        jsonrpc: "2.0",
        id: request.id,
        result: {
          protocolVersion: 1,
          agentCapabilities,
          agentInfo: { name: "Test Gemini ACP", version: "1.0.0" },
        },
      });
      return;
    }
    if (
      request.method === "session/resume" ||
      request.method === "session/load" ||
      request.method === "session/new"
    ) {
      const params = request.params || {};
      const mcpServers = Array.isArray(params.mcpServers) ? params.mcpServers : [];
      const engramEntry = mcpServers.find((server) => server?.name === "engram") || null;
      const engramProbe = engramEntry ? await probeEngramMcp(engramEntry) : null;
      const sessionId =
        typeof params.sessionId === "string" ? params.sessionId : "unexpected-new-session";
      setupReport = {
        setupMethod: request.method,
        sessionId,
        cwd: params.cwd ?? null,
        mcpServers,
        engramProbe,
        processEnv: {
          TERMAL_SESSION_ID: process.env.TERMAL_SESSION_ID ?? null,
          TERMAL_BASE_URL: process.env.TERMAL_BASE_URL ?? null,
          ENGRAM_HOME: process.env.ENGRAM_HOME ?? null,
          ENGRAM_ACTOR_ID: process.env.ENGRAM_ACTOR_ID ?? null,
          ENGRAM_ACTOR_CONTEXT: process.env.ENGRAM_ACTOR_CONTEXT ?? null,
          ENGRAM_SESSION_ID: process.env.ENGRAM_SESSION_ID ?? null,
        },
      };
      const result = {
        configOptions: [
          {
            id: "model",
            currentValue: "gemini-4-neon",
            options: [{ value: "gemini-4-neon", name: "Gemini 4 Neon" }],
          },
        ],
      };
      if (request.method === "session/new") {
        result.sessionId = "unexpected-new-session";
      }
      send({ jsonrpc: "2.0", id: request.id, result });
      return;
    }
    if (request.method === "session/set_config_option") {
      send({
        jsonrpc: "2.0",
        id: request.id,
        result: {
          configOptions: [
            {
              id: "model",
              currentValue: "gemini-4-neon",
              options: [{ value: "gemini-4-neon", name: "Gemini 4 Neon" }],
            },
          ],
        },
      });
      return;
    }
    if (request.method === "session/prompt") {
      const promptSessionId = request.params?.sessionId ?? "";
      const finalReport = { ...(setupReport || {}), promptSessionId };
      if (reportPath) {
        fs.writeFileSync(reportPath, JSON.stringify(finalReport));
      }
      send({
        jsonrpc: "2.0",
        method: "session/update",
        params: {
          sessionId: promptSessionId,
          update: {
            sessionUpdate: "agent_message_chunk",
            content: { type: "text", text: JSON.stringify(finalReport) },
          },
        },
      });
      send({
        jsonrpc: "2.0",
        id: request.id,
        result: { stopReason: "end_turn" },
      });
      return;
    }
    send({ jsonrpc: "2.0", id: request.id, result: {} });
  }).catch((err) => {
    process.stderr.write(`${err?.stack || err}\n`);
    process.exit(1);
  });
});
"#;

#[derive(Clone, Copy, Debug)]
enum GeminiResumeDispatch {
    HumanSend,
    HumanResume,
    SelectedOrdinaryResume,
    Automatic,
    OrdinarySend,
    EvaluatorFollowup,
}

fn create_engram_mcp_fixture_shim(root: &FsPath) -> PathBuf {
    let script_path = root.join("engram-mcp-fixture.mjs");
    fs::write(&script_path, ENGRAM_MCP_FIXTURE_SCRIPT)
        .expect("Engram MCP fixture script should write");
    #[cfg(windows)]
    {
        let shim = root.join("engram-mcp-fixture.cmd");
        let script = "@echo off\r\nnode \"%~dp0engram-mcp-fixture.mjs\" %*\r\n";
        fs::write(&shim, script).expect("Windows Engram MCP shim should write");
        shim
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim = root.join("engram-mcp-fixture.sh");
        let script = "#!/bin/sh\ndir=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\nexec node \"$dir/engram-mcp-fixture.mjs\" \"$@\"\n";
        fs::write(&shim, script).expect("POSIX Engram MCP shim should write");
        let mut perms = fs::metadata(&shim)
            .expect("POSIX shim metadata should read")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&shim, perms).expect("POSIX shim should be executable");
        shim
    }
}

struct PersistedGeminiFixture {
    state: TestAppStateCleanup<Box<dyn FnOnce() -> std::result::Result<(), String>>>,
    root: PathBuf,
    acp_script: PathBuf,
    project_id: String,
    parent_session_id: Option<String>,
    delegation_id: Option<String>,
    session_id: String,
    engram_home: PathBuf,
    engram_shim: PathBuf,
}

struct TestHttpServerGuard {
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    server_thread: Option<std::thread::JoinHandle<()>>,
}

impl TestHttpServerGuard {
    fn start(state: AppState) -> (Self, String) {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("test listener should bind");
        let addr = listener.local_addr().expect("listener address");
        let live_base_url = format!("http://{addr}");
        state.set_local_http_base_url(live_base_url.clone());
        listener
            .set_nonblocking(true)
            .expect("listener should be nonblocking");
        let router = app_router(state);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio server runtime should build");
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener)
                    .expect("tokio tcp listener should wrap std listener");
                let _ = axum::serve(listener, router)
                    .with_graceful_shutdown(async {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
        });
        (
            Self {
                shutdown_tx: Some(shutdown_tx),
                server_thread: Some(server_thread),
            },
            live_base_url,
        )
    }
}

impl Drop for TestHttpServerGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.server_thread.take() {
            if let Err(payload) = handle.join() {
                if std::thread::panicking() {
                    eprintln!("test HTTP server panicked during unwind: {payload:?}");
                } else {
                    panic!("test HTTP server should stop cleanly: {payload:?}");
                }
            }
        }
    }
}

fn setup_restarted_gemini(
    dispatch: GeminiResumeDispatch,
    engram_enabled: bool,
    write_declaration: bool,
    evaluator_child: bool,
) -> PersistedGeminiFixture {
    let mut state = test_app_state();
    state.agent_runtime_spawning_enabled = true;
    let root = state
        .test_temp_root
        .as_ref()
        .expect("test temp root should exist")
        .path()
        .join("gemini resume project");
    let workdir = root.join("workdir");
    let engram_home = root.join("engram home");
    fs::create_dir_all(&workdir).expect("workdir should create");
    fs::create_dir_all(&engram_home).expect("engram home should create");
    let engram_shim = create_engram_mcp_fixture_shim(&root);
    let acp_script = root.join("acp-gemini-resume-fixture.mjs");
    fs::write(&acp_script, ACP_GEMINI_RESUME_FIXTURE_SCRIPT)
        .expect("ACP Gemini fixture script should write");
    let project_id = create_test_project(&state, &root, "Restored Gemini project");
    let parent_session_id = evaluator_child
        .then(|| create_test_project_session(&state, Agent::Gemini, &project_id, &workdir));
    let delegation_id = evaluator_child.then(|| "delegation-gemini-evaluator-resume".to_owned());
    let session_id = create_test_project_session(&state, Agent::Gemini, &project_id, &workdir);
    if write_declaration {
        fs::write(root.join(".engram-project"), format!("{project_id}\n"))
            .expect(".engram-project should write");
    }
    state
        .set_external_session_id(&session_id, GEMINI_SESSION_ID.to_owned())
        .expect("stored external session id should persist");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .expect("project should exist")
            .engram = Some(EngramProjectSettings {
            enabled: engram_enabled,
            execution_observability: false,
            binary_path: Some(engram_shim.to_string_lossy().into_owned()),
            home: Some(engram_home.to_string_lossy().into_owned()),
            deadline_ms: Some(250),
            ..EngramProjectSettings::default()
        });
        if engram_enabled && write_declaration {
            inner.engram_declared_project_ids.insert(project_id.clone());
        }
        inner
            .engram_declaration_checked_project_ids
            .insert(project_id.clone());
        inner.preferences.engram.developer_name = "resume-test".to_owned();

        if let (Some(parent_id), Some(delegation_id)) = (&parent_session_id, &delegation_id) {
            inner.delegations.push(DelegationRecord {
                project_basis_recorded: true,
                original_project_id: Some(project_id.clone()),
                id: delegation_id.clone(),
                parent_session_id: parent_id.clone(),
                child_session_id: session_id.clone(),
                title: "Acceptance evaluator".to_owned(),
                agent: Agent::Gemini,
                model: Some("gemini-4-neon".to_owned()),
                cwd: workdir.to_string_lossy().into_owned(),
                mode: DelegationMode::Evaluator,
                write_policy: DelegationWritePolicy::ReadOnly,
                base_revision: None,
                status: DelegationStatus::Completed,
                created_at: stamp_now(),
                started_at: Some(stamp_now()),
                completed_at: Some(stamp_now()),
                prompt: "Evaluate".to_owned(),
                result: None,
                submitted_review_result: None,
                post_submission_transport_error: None,
                review_result_recovery_probe_attempt: None,
                review_result_recovery_error: None,
                review_result_schema_version: None,
                queued_followup_prompt_id: None,
                review_result_submission_attempt: 0,
                acceptance_evaluation: None,
                attempt: DelegationAttemptState::default(),
            });
            let index = inner
                .find_session_index(&session_id)
                .expect("session should exist");
            inner.sessions[index].session.parent_delegation_id = Some(delegation_id.clone());
        }

        let index = inner
            .find_session_index(&session_id)
            .expect("session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("session record should exist");
        record.session.model = "gemini-4-neon".to_owned();
        record.session.status = SessionStatus::Idle;
        record.gemini_conversation = Some(GeminiConversationState {
            external_id: GEMINI_SESSION_ID.to_owned(),
            model_override_applied: false,
            confirmed_reset: None,
            guidance_owed: false,
        });

        let queued_source = match dispatch {
            GeminiResumeDispatch::HumanResume | GeminiResumeDispatch::Automatic => {
                Some(QueuedPromptSource::Human)
            }
            GeminiResumeDispatch::SelectedOrdinaryResume => Some(QueuedPromptSource::User),
            GeminiResumeDispatch::HumanSend
            | GeminiResumeDispatch::OrdinarySend
            | GeminiResumeDispatch::EvaluatorFollowup => None,
        };
        if let Some(queued_source) = queued_source {
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: "saved-gemini-prompt".to_owned(),
                    timestamp: stamp_now(),
                    text: "Resume after restart and check Engram MCP".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                queued_source,
            );
            record.set_auto_dispatch_blocked(matches!(
                dispatch,
                GeminiResumeDispatch::HumanResume | GeminiResumeDispatch::SelectedOrdinaryResume
            ));
        }
        state
            .commit_locked(&mut inner)
            .expect("pre-restart state should persist");
    }

    // Simulate a TermAl restart by reloading persisted SQLite state cleanly.
    let restored = load_state(state.persistence_path.as_path())
        .expect("persisted state should reload")
        .expect("persisted state should exist");
    assert!(
        !restored.engram_declared_project_ids.contains(&project_id),
        "restarted state starts with an empty declaration cache"
    );
    *state.inner.lock().expect("state mutex poisoned") = restored;

    let capture_lifetime = state.capture_lifetime.clone();
    let release: Box<dyn FnOnce() -> std::result::Result<(), String>> = Box::new(move || {
        if capture_lifetime.stop_and_join() {
            Ok(())
        } else {
            Err("capture lifetime did not drain before fixture drop".to_owned())
        }
    });
    let state = TestAppStateCleanup::new(state, "restarted-gemini-engram-resume", release);

    PersistedGeminiFixture {
        state,
        root,
        acp_script,
        project_id,
        parent_session_id,
        delegation_id,
        session_id,
        engram_home,
        engram_shim,
    }
}

fn run_restarted_gemini_turn(
    fixture: &PersistedGeminiFixture,
    dispatch: GeminiResumeDispatch,
    disable_resume_capability: bool,
) -> Value {
    struct AcpTurnTeardownGuard<'a> {
        state: &'a AppState,
        session_id: &'a str,
        #[cfg(windows)]
        waiter_rx: Option<mpsc::Receiver<()>>,
        #[cfg(windows)]
        writer_rx: Option<mpsc::Receiver<()>>,
    }

    impl Drop for AcpTurnTeardownGuard<'_> {
        fn drop(&mut self) {
            let mut failures = Vec::new();
            let runtime = {
                let mut inner = self
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner
                    .find_session_index(self.session_id)
                    .map(|index| {
                        std::mem::replace(&mut inner.sessions[index].runtime, SessionRuntime::None)
                    })
                    .unwrap_or(SessionRuntime::None)
            };
            let mut terminated = true;
            if let SessionRuntime::Acp(handle) = runtime {
                let process = handle.process.clone();
                if let Err(first_err) = handle.kill() {
                    if let Err(retry_err) = handle.kill() {
                        failures.push(format!(
                            "ACP fixture runtime kill failed ({first_err:#}; retry: {retry_err:#})"
                        ));
                        if let Err(fallback_err) = kill_child_process(&process, "Gemini") {
                            failures.push(format!(
                                "ACP fixture fallback process kill failed: {fallback_err:#}"
                            ));
                            terminated = false;
                        }
                    }
                }
                // Drop `handle` before waiting so `input_tx` closes and the ACP
                // writer closes child stdin even if termination failed.
                drop(handle);
                if terminated {
                    if let Err(err) = process.wait() {
                        failures.push(format!("ACP fixture process wait failed: {err}"));
                        #[cfg(windows)]
                        {
                            terminated = false;
                        }
                    }
                }
            }
            TEST_DEDICATED_COMMAND.with(|slot| slot.borrow_mut().take());
            #[cfg(windows)]
            {
                TEST_DEDICATED_ACP_INITIALIZE_UNTIMED.with(|slot| slot.replace(false));
                // Clear unused senders first so recv_timeout() returns
                // Disconnected immediately if ACP never spawned, while still
                // waiting deterministically when termination succeeded.
                TEST_DEDICATED_WAITER.with(|slot| slot.borrow_mut().take());
                TEST_DEDICATED_WRITER.with(|slot| slot.borrow_mut().take());
                if terminated {
                    if let Some(rx) = self.waiter_rx.take() {
                        if let Err(mpsc::RecvTimeoutError::Timeout) =
                            rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                        {
                            failures.push("ACP fixture waiter thread did not exit".to_owned());
                        }
                    }
                    if let Some(rx) = self.writer_rx.take() {
                        if let Err(mpsc::RecvTimeoutError::Timeout) =
                            rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD)
                        {
                            failures.push("ACP fixture writer thread did not exit".to_owned());
                        }
                    }
                }
            }
            if !failures.is_empty() {
                let detail = failures.join("; ");
                if std::thread::panicking() {
                    eprintln!("ACP fixture teardown during unwind failed: {detail}");
                } else {
                    panic!("{detail}");
                }
            }
        }
    }

    let report_path = fixture
        .root
        .join(format!("acp-report-{}.json", Uuid::new_v4().simple()));
    let mut acp_command = Command::new("node");
    acp_command
        .arg(&fixture.acp_script)
        .env(FIXTURE_REPORT_PATH_ENV, &report_path);
    if disable_resume_capability {
        acp_command.env(FIXTURE_DISABLE_RESUME_ENV, "1");
    }
    TEST_DEDICATED_COMMAND.with(|slot| slot.replace(Some(acp_command)));
    #[cfg(windows)]
    let (waiter_rx, writer_rx) = {
        TEST_DEDICATED_ACP_INITIALIZE_UNTIMED.with(|slot| slot.replace(true));
        let (waiter_tx, waiter_rx) = mpsc::channel();
        let (writer_tx, writer_rx) = mpsc::channel();
        TEST_DEDICATED_WAITER.with(|slot| slot.replace(Some(waiter_tx)));
        TEST_DEDICATED_WRITER.with(|slot| slot.replace(Some(writer_tx)));
        (waiter_rx, writer_rx)
    };
    // Arm teardown before dispatch so a post-launch error or panic also
    // detaches, terminates, and reaps the ACP runtime and its worker threads.
    let teardown = AcpTurnTeardownGuard {
        state: &fixture.state,
        session_id: &fixture.session_id,
        #[cfg(windows)]
        waiter_rx: Some(waiter_rx),
        #[cfg(windows)]
        writer_rx: Some(writer_rx),
    };

    let request = SendMessageRequest {
        text: "Resume after restart and check Engram MCP".to_owned(),
        expanded_text: None,
        attachments: Vec::new(),
        source_session_id: None,
        source_mailbox: None,
    };
    let mut events = fixture.state.subscribe_events();
    let dispatch_result = match dispatch {
        GeminiResumeDispatch::HumanSend => fixture
            .state
            .dispatch_human_turn(&fixture.session_id, request)
            .and_then(|result| match result {
                DispatchTurnResult::Dispatched(dispatch)
                | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                    deliver_turn_dispatch(&fixture.state, dispatch)
                        .into_public_result()
                        .map(|_| ())
                }
                DispatchTurnResult::Queued => {
                    Err(ApiError::internal("expected immediate human dispatch"))
                }
            }),
        GeminiResumeDispatch::HumanResume => fixture
            .state
            .resume_session_queue(&fixture.session_id)
            .map(|_| ()),
        GeminiResumeDispatch::SelectedOrdinaryResume => {
            let selection = {
                let inner = fixture.state.inner.lock().expect("state mutex poisoned");
                let record = &inner.sessions[inner
                    .find_session_index(&fixture.session_id)
                    .expect("session should exist")];
                HumanPromptSelection {
                    prompt: projected_pending_prompts(record)[0].clone(),
                    session_mutation_stamp: record.mutation_stamp,
                }
            };
            fixture
                .state
                .resume_selected_human_prompt(&fixture.session_id, selection)
                .map(|_| ())
        }
        GeminiResumeDispatch::Automatic => fixture
            .state
            .start_next_queued_turn_off_lock(&fixture.session_id, false, false)
            .map_err(|err| ApiError::internal(format!("{err:#}")))
            .and_then(|started| {
                let started = started.ok_or_else(|| {
                    ApiError::internal("expected automatic drain to start queued human prompt")
                })?;
                deliver_turn_dispatch(&fixture.state, started.dispatch)
                    .into_public_result()
                    .map(|_| ())
            }),
        GeminiResumeDispatch::OrdinarySend => fixture
            .state
            .dispatch_turn(&fixture.session_id, request)
            .and_then(|result| match result {
                DispatchTurnResult::Dispatched(dispatch)
                | DispatchTurnResult::DispatchedAfterQueue(dispatch) => {
                    deliver_turn_dispatch(&fixture.state, dispatch)
                        .into_public_result()
                        .map(|_| ())
                }
                DispatchTurnResult::Queued => {
                    Err(ApiError::internal("expected immediate ordinary dispatch"))
                }
            }),
        GeminiResumeDispatch::EvaluatorFollowup => fixture
            .state
            .followup_human_delegation_request(
                fixture
                    .parent_session_id
                    .as_deref()
                    .expect("evaluator parent session should exist"),
                fixture
                    .delegation_id
                    .as_deref()
                    .expect("evaluator delegation should exist"),
                request,
            )
            .map(|_| ()),
    };
    dispatch_result.expect("resumed Gemini turn should dispatch");

    // Wait deterministically on the state event stream until the resumed turn
    // completes (status transitions back to Idle or Error).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio test runtime should build");
    rt.block_on(async {
        loop {
            let finished = {
                let inner = fixture.state.inner.lock().expect("state mutex poisoned");
                let index = inner
                    .find_session_index(&fixture.session_id)
                    .expect("session should exist");
                let status = inner.sessions[index].session.status;
                !matches!(status, SessionStatus::Active | SessionStatus::Approval)
            };
            if finished {
                break;
            }
            match events.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    // Explicitly run teardown now so the ACP subprocess and its helper threads
    // have fully exited before returning.
    drop(teardown);

    let report_bytes = fs::read(&report_path).unwrap_or_else(|err| {
        let inner = fixture.state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&fixture.session_id)
            .expect("session should exist");
        let record = &inner.sessions[index];
        panic!(
            "ACP fixture did not write report ({err}); status={:?}, preview={}",
            record.session.status, record.session.preview
        )
    });
    serde_json::from_slice(&report_bytes).expect("ACP report should parse as JSON")
}

fn assert_delegation_mcp_server_entry(
    report: &Value,
    session_id: &str,
    expected_base_url: &str,
) -> Value {
    let servers = report["mcpServers"]
        .as_array()
        .expect("mcpServers should be an array");
    let delegation = servers
        .iter()
        .find(|server| {
            server.get("name").and_then(Value::as_str) == Some(TERMAL_DELEGATION_MCP_SERVER_NAME)
        })
        .expect("resumed Gemini ACP session must retain termal-delegation MCP");
    let args: Vec<&str> = delegation["args"]
        .as_array()
        .expect("delegation args should be an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(args.first().copied(), Some("delegation-mcp"));
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--parent-session-id", session_id]),
        "delegation MCP must preserve parent session id: {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--base-url", expected_base_url]),
        "delegation MCP must preserve base URL: {args:?}"
    );
    assert!(
        args.contains(&TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG),
        "Gemini ACP delegation MCP must keep --compact-tools: {args:?}"
    );
    delegation.clone()
}

fn assert_eligible_gemini_resume(
    fixture: &PersistedGeminiFixture,
    report: &Value,
    expected_setup_method: &str,
) {
    assert_eq!(
        report["setupMethod"].as_str(),
        Some(expected_setup_method),
        "expected {expected_setup_method}, got {report}"
    );
    assert_eq!(report["sessionId"].as_str(), Some(GEMINI_SESSION_ID));
    assert_eq!(report["promptSessionId"].as_str(), Some(GEMINI_SESSION_ID));

    assert_delegation_mcp_server_entry(
        report,
        &fixture.session_id,
        &fixture.state.local_http_base_url(),
    );

    let servers = report["mcpServers"].as_array().unwrap();
    let engram = servers
        .iter()
        .find(|server| server.get("name").and_then(Value::as_str) == Some(ENGRAM_MCP_SERVER_NAME))
        .unwrap_or_else(|| {
            panic!("eligible resumed Gemini ACP session omitted engram MCP: {report}")
        });
    assert_eq!(
        engram["command"].as_str(),
        Some(fixture.engram_shim.to_string_lossy().as_ref())
    );
    let engram_args: Vec<&str> = engram["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let project_file = engram_args
        .windows(2)
        .find(|pair| pair[0] == "--project-file")
        .map(|pair| pair[1])
        .expect("engram MCP args should include --project-file");
    assert_eq!(
        fs::canonicalize(project_file).unwrap(),
        fs::canonicalize(fixture.root.join(".engram-project")).unwrap()
    );
    assert!(
        engram_args.contains(&"mcp"),
        "engram MCP args must invoke mcp subcommand: {engram_args:?}"
    );
    assert!(
        engram_args
            .windows(2)
            .any(|pair| pair == ["--home", fixture.engram_home.to_string_lossy().as_ref()]),
        "engram MCP args must carry home: {engram_args:?}"
    );
    assert!(
        engram_args
            .windows(2)
            .any(|pair| pair == ["--session-id", fixture.session_id.as_str()]),
        "engram MCP args must carry session id: {engram_args:?}"
    );
    assert!(
        engram_args
            .windows(2)
            .any(|pair| pair == ["--actor-id", "resume-test/gemini"]),
        "engram MCP args must carry actor id: {engram_args:?}"
    );

    let env = &report["processEnv"];
    assert_eq!(
        env["TERMAL_SESSION_ID"].as_str(),
        Some(fixture.session_id.as_str())
    );
    assert_eq!(
        env["ENGRAM_HOME"].as_str(),
        Some(fixture.engram_home.to_string_lossy().as_ref())
    );
    assert_eq!(env["ENGRAM_ACTOR_ID"].as_str(), Some("resume-test/gemini"));
    assert_eq!(
        env["ENGRAM_SESSION_ID"].as_str(),
        Some(fixture.session_id.as_str())
    );
    let actor_context = env["ENGRAM_ACTOR_CONTEXT"]
        .as_str()
        .expect("ENGRAM_ACTOR_CONTEXT should be present");
    assert!(
        actor_context.starts_with("agent=gemini;model="),
        "unexpected actor context: {actor_context}"
    );

    let probe = &report["engramProbe"];
    let discovered_tools: Vec<&str> = probe["tools"]
        .as_array()
        .expect("engram MCP tools/list should succeed on first resumed turn")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        discovered_tools.contains(&"next"),
        "resumed Gemini turn must discover read-only Engram `next` tool: {discovered_tools:?}"
    );
    assert_eq!(probe["nextCall"]["peek"].as_bool(), Some(true));
    let observed_cli_args: Vec<&str> = probe["nextCall"]["cliArgs"]
        .as_array()
        .expect("engram MCP probe should report observed CLI args")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let observed_project_file = observed_cli_args
        .windows(2)
        .find(|pair| pair[0] == "--project-file")
        .map(|pair| pair[1])
        .expect("engram MCP child should receive --project-file");
    assert_eq!(
        fs::canonicalize(observed_project_file).unwrap(),
        fs::canonicalize(fixture.root.join(".engram-project")).unwrap()
    );
    assert!(
        observed_cli_args
            .windows(2)
            .any(|pair| pair == ["--home", fixture.engram_home.to_string_lossy().as_ref()]),
        "engram MCP child must preserve spaced --home path: {observed_cli_args:?}"
    );
    assert_eq!(
        probe["nextCall"]["env"]["ENGRAM_HOME"].as_str(),
        Some(fixture.engram_home.to_string_lossy().as_ref())
    );
    assert_eq!(
        probe["nextCall"]["env"]["ENGRAM_SESSION_ID"].as_str(),
        Some(fixture.session_id.as_str())
    );
    assert_eq!(
        probe["nextCall"]["env"]["ENGRAM_ACTOR_ID"].as_str(),
        Some("resume-test/gemini")
    );

    let inner = fixture.state.inner.lock().expect("state mutex poisoned");
    let index = inner
        .find_session_index(&fixture.session_id)
        .expect("session should exist");
    let record = &inner.sessions[index];
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert_eq!(
        record.external_session_id.as_deref(),
        Some(GEMINI_SESSION_ID)
    );
    assert!(
        record.engram_mcp_installed.is_some(),
        "host must record engram_mcp_installed for the resumed Gemini runtime"
    );
    assert!(
        inner
            .engram_declared_project_ids
            .contains(&fixture.project_id),
        "project declaration cache should reflect the verified declaration"
    );
}

#[test]
fn restarted_gemini_human_send_discovers_and_invokes_engram_mcp_on_first_turn() {
    let fixture = setup_restarted_gemini(GeminiResumeDispatch::HumanSend, true, true, false);

    // Bind a live TermAl HTTP router before the resumed turn so the emitted ACP
    // `termal-delegation` descriptor points directly at this running server.
    // Declared after `fixture` so LIFO drop stops and joins the server before
    // `fixture` waits on its `TestTempRoot` cleanup receipt.
    let (_server, live_base_url) = TestHttpServerGuard::start((*fixture.state).clone());

    let report = run_restarted_gemini_turn(&fixture, GeminiResumeDispatch::HumanSend, false);
    assert_eligible_gemini_resume(&fixture, &report, "session/resume");

    // Verify TermAl delegation MCP remains usable for the resumed session using
    // the exact session id, base URL, and compact-tools mode emitted in ACP
    // `mcpServers`.
    let delegation =
        assert_delegation_mcp_server_entry(&report, &fixture.session_id, &live_base_url);
    let delegation_args: Vec<&str> = delegation["args"]
        .as_array()
        .expect("delegation args should be an array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let emitted_session_id = delegation_args
        .windows(2)
        .find(|pair| pair[0] == "--parent-session-id")
        .map(|pair| pair[1])
        .expect("delegation args should include --parent-session-id");
    let emitted_base_url = delegation_args
        .windows(2)
        .find(|pair| pair[0] == "--base-url")
        .map(|pair| pair[1])
        .expect("delegation args should include --base-url");
    let emitted_compact = delegation_args.contains(&TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG);

    let bridge =
        TermalDelegationMcpBridge::new(emitted_session_id.to_owned(), emitted_base_url.to_owned())
            .expect("delegation MCP bridge should build")
            .with_compact_tools(emitted_compact);
    let tools_reply = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }))
        .expect("delegation MCP tools/list should succeed")
        .expect("delegation MCP tools/list should respond");
    let delegation_tools: Vec<&str> = tools_reply
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("delegation MCP should expose tools")
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    assert!(
        delegation_tools.contains(&"termal_list_mailboxes"),
        "delegation MCP must remain available for resumed Gemini root session: {delegation_tools:?}"
    );
    let mailbox_reply = bridge
        .handle_message(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "termal_list_mailboxes",
                "arguments": {}
            }
        }))
        .expect("delegation MCP termal_list_mailboxes should succeed")
        .expect("delegation MCP termal_list_mailboxes should respond");
    assert_eq!(
        mailbox_reply
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(false),
        "delegation MCP call should succeed: {mailbox_reply}"
    );
}

#[test]
fn restarted_gemini_all_resume_paths_and_session_load_restore_engram_mcp() {
    for (dispatch, disable_resume, expected_method) in [
        (GeminiResumeDispatch::HumanResume, false, "session/resume"),
        (
            GeminiResumeDispatch::SelectedOrdinaryResume,
            false,
            "session/resume",
        ),
        (GeminiResumeDispatch::Automatic, false, "session/resume"),
        (GeminiResumeDispatch::OrdinarySend, false, "session/resume"),
        (GeminiResumeDispatch::HumanSend, true, "session/load"),
    ] {
        let fixture = setup_restarted_gemini(dispatch, true, true, false);
        let report = run_restarted_gemini_turn(&fixture, dispatch, disable_resume);
        assert_eligible_gemini_resume(&fixture, &report, expected_method);
    }
}

#[test]
fn restarted_gemini_ineligible_sessions_omit_engram_mcp_and_keep_delegation() {
    for (label, dispatch, enabled, declared, evaluator_child) in [
        (
            "disabled-project",
            GeminiResumeDispatch::HumanSend,
            false,
            true,
            false,
        ),
        (
            "undeclared-project",
            GeminiResumeDispatch::HumanSend,
            true,
            false,
            false,
        ),
        (
            "acceptance-evaluator-child",
            GeminiResumeDispatch::EvaluatorFollowup,
            true,
            true,
            true,
        ),
    ] {
        let fixture = setup_restarted_gemini(dispatch, enabled, declared, evaluator_child);
        let report = run_restarted_gemini_turn(&fixture, dispatch, false);
        assert_eq!(
            report["setupMethod"].as_str(),
            Some("session/resume"),
            "{label}: expected session/resume"
        );
        assert_eq!(
            report["sessionId"].as_str(),
            Some(GEMINI_SESSION_ID),
            "{label}: stored external session id must be preserved"
        );
        assert_delegation_mcp_server_entry(
            &report,
            &fixture.session_id,
            &fixture.state.local_http_base_url(),
        );
        let servers = report["mcpServers"].as_array().unwrap();
        assert!(
            !servers.iter().any(|server| {
                server.get("name").and_then(Value::as_str) == Some(ENGRAM_MCP_SERVER_NAME)
            }),
            "{label}: ineligible session must not receive engram MCP: {report}"
        );
        assert!(
            report["engramProbe"].is_null(),
            "{label}: ineligible session must not probe engram MCP"
        );
        for name in ENGRAM_AGENT_PROCESS_ENV_NAMES {
            assert!(
                report["processEnv"][name].is_null(),
                "{label}: ineligible session must not inherit {name}"
            );
        }
        let inner = fixture.state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&fixture.session_id)
            .expect("session should exist");
        assert!(
            inner.sessions[index].engram_mcp_installed.is_none(),
            "{label}: engram_mcp_installed must stay None"
        );
        assert_eq!(
            inner.sessions[index].external_session_id.as_deref(),
            Some(GEMINI_SESSION_ID)
        );
    }
}
