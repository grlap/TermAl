// Owns the reload of a thread before a resume that carries thread-scoped
// configuration the thread was not loaded with. The app-server keeps a thread
// in memory after TermAl detaches from it, and a resume of a thread it still
// holds joins that thread and ignores the configuration sent with the
// request. Archiving the thread unloads it and unarchiving restores it, so
// the resume that follows loads it with the configuration it carries.
// Hooks into the module's thread setup (thread_setup.rs): the original setup
// slot owns the newest parked prompt across all three requests, and every
// continuation rejects a stale slot identity. A thread the reload archived is
// restored whoever owns the slot by then, and the reload holds the thread's
// one load until it is over, so no other resume of the thread runs beside it.
// Also owns the restore of a thread a reload that is over left announced
// archived: it is the thread's one load too, and it is tried once for each
// announcement. An archive or unarchive asked for outside a reload takes the
// thread over from a reload that is over.
// Does not own the decision that a reload is due or the resume request
// itself (thread_setup.rs), the record of what each thread was loaded with,
// which threads a reload may have left archived and which load is in flight
// (runtime/mod.rs), seeing the app-server's announcements (events.rs), or
// the manual archive actions (thread_actions.rs).
// Neither request replays a rollout. Sibling stdout activity must not stretch
// them into the thread/resume patience budget.

#[cfg(test)]
use crate::codex::TestCodexReplyWaiterDone;
use crate::codex::responses::{
    SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE, SHARED_CODEX_RESPONSE_POLL_SLICE,
    wait_for_shared_codex_response_while_server_active,
};
use crate::codex::rpc::{start_codex_json_rpc_request_with_id, wait_for_codex_json_rpc_response};
use crate::codex::thread_recovery::is_lost_codex_rollout_error;
use crate::codex::{
    CodexThreadSetupAbort, SHARED_CODEX_THREAD_SETUP_TIMEOUT, SharedCodexStdinContextState,
    abort_shared_codex_thread_setup, fail_shared_codex_turn_without_runtime_exit,
    finish_shared_codex_thread_setup_or_return_load, handle_shared_codex_prompt_command_result,
    handle_shared_codex_thread_setup_response_error_if_current, set_shared_codex_writer_context,
    shared_codex_thread_setup_is_current,
};
use crate::runtime::{
    CodexPendingRequestMap, CodexResponseError, CodexRuntimeCommand, CodexThreadArchiveOutcome,
    LoadedThreadRequest, SharedCodexSessionMap, SharedCodexSessions, SharedCodexThreadLoad,
    SharedCodexThreadMap,
};
use crate::session::RuntimeToken;
use crate::state::AppState;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::time::Duration;
use uuid::Uuid;

pub(crate) const CODEX_THREAD_RELOAD_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the reply to each reload request is awaited.
#[cfg(not(test))]
const RELOAD_REPLY_LIMIT: Option<Duration> = Some(CODEX_THREAD_RELOAD_REQUEST_TIMEOUT);
// A test answers each request itself, or injects the timeout as its reply.
// There the wait follows the reply alone, and the only limit is the deadlock
// guard on the test's own wait for the waiter to exit.
#[cfg(test)]
const RELOAD_REPLY_LIMIT: Option<Duration> = None;

/// The two requests that precede the resume.
#[derive(Clone)]
enum ReloadRequest {
    Archive,
    /// Carries what became of the archive before it.
    Unarchive(CodexThreadArchiveOutcome),
}

impl ReloadRequest {
    fn method(&self) -> &'static str {
        match self {
            Self::Archive => "thread/archive",
            Self::Unarchive(_) => "thread/unarchive",
        }
    }
}

/// Starts the reload for the resume in `resume_params`. The writer returns at
/// once, so sibling sessions, cancellation and responses keep flowing.
pub(crate) fn start_shared_codex_thread_reload(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    setup_request_id: &str,
    resume_params: Value,
    load: Arc<SharedCodexThreadLoad>,
) -> Result<()> {
    // From here the thread's archive notifications are this reload's own,
    // until the thread is seen restored.
    if let Some(thread_id) = resume_params["threadId"].as_str() {
        sessions.begin_thread_reload(thread_id);
    }
    send_reload_request(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        input_tx,
        writer_context,
        session_id,
        setup_request_id,
        ReloadRequest::Archive,
        resume_params,
        load,
    )
}

/// The writer's half of the second request: the archive is over. A stop or
/// detach may have taken the setup since; the thread is restored all the
/// same, and the resume that follows then loads it for nobody.
pub(crate) fn handle_shared_codex_unarchive_thread_for_reload(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    archive: CodexThreadArchiveOutcome,
    resume_params: Value,
    load: Arc<SharedCodexThreadLoad>,
) -> Result<()> {
    let generation = current_shared_codex_setup_generation(sessions, session_id, &request_id);
    if resume_params["threadId"]
        .as_str()
        .is_some_and(|thread_id| sessions.thread_taken_over(thread_id))
    {
        // The unarchive would undo what that request asked for.
        handle_shared_codex_thread_setup_response_error_if_current(
            sessions,
            state,
            runtime_id,
            session_id,
            &request_id,
            CODEX_THREAD_RELOAD_REQUEST_TIMEOUT,
            CodexResponseError::JsonRpc(RELOAD_TAKEN_OVER.to_owned()),
        );
        return Ok(());
    }
    let sent = send_reload_request(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        input_tx,
        writer_context,
        session_id,
        &request_id,
        ReloadRequest::Unarchive(archive),
        resume_params,
        load,
    );
    match generation {
        Some(generation) => handle_shared_codex_prompt_command_result(
            state,
            session_id,
            &RuntimeToken::Codex(runtime_id.to_owned()),
            generation,
            sent,
        ),
        None => sent,
    }
}

/// The writer's half of the resume: the thread is restored and no longer in
/// the app-server's memory, so this resume loads it with its configuration.
pub(crate) fn handle_shared_codex_resume_thread_after_reload(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    thread_sessions: &SharedCodexThreadMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    request_id: String,
    resume_params: Value,
    load: Arc<SharedCodexThreadLoad>,
) -> Result<()> {
    let Some(generation) = current_shared_codex_setup_generation(sessions, session_id, &request_id)
    else {
        return resume_reloaded_thread_for_nobody(
            writer,
            pending_requests,
            state,
            runtime_id,
            sessions,
            writer_context,
            resume_params,
            load,
        );
    };
    let sent = match finish_shared_codex_thread_setup_or_return_load(
        writer,
        pending_requests,
        state,
        runtime_id,
        sessions,
        thread_sessions,
        input_tx,
        writer_context,
        session_id,
        request_id,
        "thread/resume",
        resume_params,
        Some(load),
    ) {
        // A stop came between the check above and the one the setup makes
        // itself. Nothing was sent, and the thread is still unloaded.
        Ok(Some((resume_params, load))) => {
            return resume_reloaded_thread_for_nobody(
                writer,
                pending_requests,
                state,
                runtime_id,
                sessions,
                writer_context,
                resume_params,
                load,
            );
        }
        Ok(None) => Ok(()),
        Err(err) => Err(err),
    };
    handle_shared_codex_prompt_command_result(
        state,
        session_id,
        &RuntimeToken::Codex(runtime_id.to_owned()),
        generation,
        sent,
    )
}

/// The writer's half of a restore: a reload that is over left `thread_id`
/// announced archived. A load that began since restores the thread itself, so
/// this one stands down: two of them would each see the other's work as a
/// thread the store lost. Nobody is told how it ends. A thread that stays
/// archived stays marked, and its next prompt reloads it.
pub(crate) fn handle_shared_codex_restore_thread_after_reload(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    sessions: &SharedCodexSessionMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    thread_id: String,
) -> Result<()> {
    let Some(load) = SharedCodexSessions::begin_thread_restore(sessions, input_tx, &thread_id)
    else {
        return Ok(());
    };
    let request_id = Uuid::new_v4().to_string();
    #[cfg(test)]
    let waiter_done = TestCodexReplyWaiterDone(request_id.clone());
    set_shared_codex_writer_context(
        writer_context,
        format!("jsonrpc_request method=thread/unarchive id={request_id} thread={thread_id}"),
    );
    let pending = start_codex_json_rpc_request_with_id(
        writer,
        pending_requests,
        request_id,
        "thread/unarchive",
        json!({"threadId": thread_id}),
    )?;
    let pending_requests = pending_requests.clone();
    let sessions = sessions.clone();
    std::thread::spawn(move || {
        // Declared first, so it is dropped after everything below has run.
        #[cfg(test)]
        let _waiter_done = waiter_done;
        // The setups that waited for this restore go on when it is recorded.
        let load = load;
        match wait_for_codex_json_rpc_response(
            &pending_requests,
            pending,
            "thread/unarchive",
            RELOAD_REPLY_LIMIT,
        ) {
            Ok(_) => {
                // A thread that was archived is in nobody's memory.
                sessions.forget_thread_config(&thread_id);
                sessions.end_thread_reload(&thread_id);
                // Nothing loads it until the session's next prompt.
                load.note_thread_left_unloaded();
            }
            // Something else restored it since it was announced archived.
            Err(CodexResponseError::JsonRpc(detail)) if is_nothing_archived_refusal(&detail) => {
                sessions.end_thread_reload(&thread_id);
            }
            Err(_) => {}
        }
        drop(load);
    });
    Ok(())
}

/// A request that needs its thread in the app-server's memory must not run
/// beside a load of that thread: compacting right after a stop would find the
/// thread unloaded while the stopped reload is still putting it back. Such a
/// request is kept with the setups waiting for that load and comes back to
/// the writer when the load settles. Any other command is returned at once.
///
/// After a restore that left the thread out of memory, and until a load of
/// it begins, such a request is answered here with that reason and not sent.
///
/// A request whose caller has stopped waiting is dropped here, unsent. The
/// writer asks for every command it takes, so that holds for a request still
/// in the writer's queue and for one a settled load hands back: neither
/// starts after its failure was reported.
pub(crate) fn shared_codex_command_ready_for_writer(
    sessions: &SharedCodexSessionMap,
    command: CodexRuntimeCommand,
) -> Option<CodexRuntimeCommand> {
    if let CodexRuntimeCommand::JsonRpcRequest { caller_gave_up, .. } = &command
        && caller_gave_up.load(Ordering::SeqCst)
    {
        return None;
    }
    let thread_id = match &command {
        CodexRuntimeCommand::JsonRpcRequest { method, params, .. }
            if method == "thread/compact/start" =>
        {
            params
                .get("threadId")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        _ => None,
    };
    let Some(thread_id) = thread_id else {
        return Some(command);
    };
    match sessions.admit_request_for_loaded_thread(&thread_id, command) {
        LoadedThreadRequest::Send(command) => Some(command),
        LoadedThreadRequest::Kept => None,
        LoadedThreadRequest::ThreadNotLoaded(command) => {
            // The app-server would refuse it. Say why, and what loads the
            // thread.
            if let CodexRuntimeCommand::JsonRpcRequest {
                method,
                response_tx,
                ..
            } = command
            {
                let _ = response_tx.send(Err(CodexResponseError::JsonRpc(format!(
                    "`{method}` was not sent: Codex restored the thread from its archive and \
                     has not loaded it yet. The session's next prompt loads it"
                ))));
            }
            None
        }
    }
}

/// The writer is about to send `method` for a caller outside a reload. An
/// archive or unarchive asked for by a user or a delegation release takes
/// the thread over from a reload, whether it is over or a stopped one is
/// still in flight: what the app-server announces next is that request's
/// doing and must not be undone as the reload's.
pub(crate) fn note_shared_codex_thread_request_outside_reload(
    sessions: &SharedCodexSessionMap,
    method: &str,
    params: &Value,
) {
    if matches!(method, "thread/archive" | "thread/unarchive")
        && let Some(thread_id) = params.get("threadId").and_then(Value::as_str)
    {
        sessions.take_thread_over_from_reload(thread_id);
    }
}

/// The setup that asked for this reload was stopped after its thread was
/// unloaded. Before reloads a stop left the thread in the app-server's
/// memory, and actions on an idle session count on that (compacting needs a
/// loaded thread). So the load is finished for nobody: the resume is sent
/// with the stopped prompt's parameters, binds no session and starts no
/// turn. The load is held until the reply, and what the thread was loaded
/// with is recorded for the next resume to compare.
fn resume_reloaded_thread_for_nobody(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    writer_context: Option<&SharedCodexStdinContextState>,
    resume_params: Value,
    load: Arc<SharedCodexThreadLoad>,
) -> Result<()> {
    let Some(thread_id) = resume_params["threadId"].as_str().map(str::to_owned) else {
        return Ok(());
    };
    if sessions.thread_taken_over(&thread_id) {
        // An archive asked for since owns the thread; loading it is not ours.
        return Ok(());
    }
    let config = resume_params.get("config").cloned();
    let request_id = Uuid::new_v4().to_string();
    #[cfg(test)]
    let waiter_done = TestCodexReplyWaiterDone(request_id.clone());
    set_shared_codex_writer_context(
        writer_context,
        format!("jsonrpc_request method=thread/resume id={request_id} thread={thread_id}"),
    );
    let pending = start_codex_json_rpc_request_with_id(
        writer,
        pending_requests,
        request_id,
        "thread/resume",
        resume_params,
    )?;
    let pending_requests = pending_requests.clone();
    let sessions = sessions.clone();
    let state = state.clone();
    let runtime_id = runtime_id.to_owned();
    std::thread::spawn(move || {
        // Declared first, so it is dropped after everything below has run.
        #[cfg(test)]
        let _waiter_done = waiter_done;
        let load = load;
        // A resume replays the rollout, so it gets the patience of any other
        // resume, not the short limit of the archive requests.
        match wait_for_shared_codex_response_while_server_active(
            &pending_requests,
            pending,
            "thread/resume",
            &state,
            &runtime_id,
            SHARED_CODEX_THREAD_SETUP_TIMEOUT,
            SHARED_CODEX_RESPONSE_MAX_WAIT_WHILE_ACTIVE,
            SHARED_CODEX_RESPONSE_POLL_SLICE,
        ) {
            Ok(_) => {
                if let Some(config) = config {
                    sessions.note_thread_config(&thread_id, config);
                }
            }
            // The app-server may still load it; what it holds is unknown.
            Err(CodexResponseError::Timeout(_) | CodexResponseError::Transport(_)) => {
                sessions.note_thread_config(&thread_id, Value::Null);
            }
            Err(CodexResponseError::JsonRpc(_)) => {}
        }
        drop(load);
    });
    Ok(())
}

/// The turn generation of the setup `request_id`, while it still owns the
/// session's slot.
pub(crate) fn current_shared_codex_setup_generation(
    sessions: &SharedCodexSessionMap,
    session_id: &str,
    request_id: &str,
) -> Option<u64> {
    let sessions = sessions
        .lock()
        .expect("shared Codex session mutex poisoned");
    sessions
        .get(session_id)
        .and_then(|session| session.pending_thread_setup.as_ref())
        .filter(|setup| setup.request_id == request_id)
        .map(|setup| setup.command.active_turn_generation)
}

/// What a turn is told when an archive or unarchive asked for elsewhere
/// overtook its reload.
const RELOAD_TAKEN_OVER: &str = "Codex stopped reloading the thread because another request \
     archived or restored it meanwhile. The prompt was not sent";

/// The app-server's answer that the thread has no archived rollout.
fn is_nothing_archived_refusal(detail: &str) -> bool {
    detail.contains("no archived rollout found for thread id ")
}

fn send_reload_request(
    writer: &mut impl Write,
    pending_requests: &CodexPendingRequestMap,
    state: &AppState,
    runtime_id: &str,
    sessions: &SharedCodexSessionMap,
    input_tx: &Sender<CodexRuntimeCommand>,
    writer_context: Option<&SharedCodexStdinContextState>,
    session_id: &str,
    setup_request_id: &str,
    request: ReloadRequest,
    resume_params: Value,
    load: Arc<SharedCodexThreadLoad>,
) -> Result<()> {
    let method = request.method();
    let thread_id = resume_params["threadId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let reload_request_id = Uuid::new_v4().to_string();
    #[cfg(test)]
    let waiter_done = TestCodexReplyWaiterDone(reload_request_id.clone());
    set_shared_codex_writer_context(
        writer_context,
        format!("jsonrpc_request method={method} id={reload_request_id} session={session_id}"),
    );
    let pending = start_codex_json_rpc_request_with_id(
        writer,
        pending_requests,
        reload_request_id,
        method,
        json!({"threadId": thread_id}),
    )?;
    let pending_requests = pending_requests.clone();
    let state = state.clone();
    let sessions = sessions.clone();
    let runtime_id = runtime_id.to_owned();
    let session_id = session_id.to_owned();
    let request_id = setup_request_id.to_owned();
    let input_tx = input_tx.clone();
    std::thread::spawn(move || {
        // Declared first, so it is dropped after everything below has run.
        #[cfg(test)]
        let _waiter_done = waiter_done;
        // The thread's load is over when this waiter has not passed it on.
        let load = load;
        let result = wait_for_codex_json_rpc_response(
            &pending_requests,
            pending,
            method,
            RELOAD_REPLY_LIMIT,
        );
        let current = shared_codex_thread_setup_is_current(&sessions, &session_id, &request_id);
        // A request the app-server refused is an answer about the thread, not
        // a failure of the reload: an earlier reload that stopped half way
        // left the thread archived, and its unarchive is still to come.
        let unarchive = |archive: CodexThreadArchiveOutcome, resume_params: Value| {
            CodexRuntimeCommand::UnarchiveThreadForReload {
                session_id: session_id.clone(),
                request_id: request_id.clone(),
                archive,
                resume_params,
                load: load.clone(),
            }
        };
        let taken_over = sessions.thread_taken_over(&thread_id);
        let next = match (request, result) {
            // An archive or unarchive asked for elsewhere owns the thread
            // now. Another step of this reload would undo it.
            _ if taken_over => Err(CodexResponseError::JsonRpc(RELOAD_TAKEN_OVER.to_owned())),
            // The unarchive is sent whatever became of the archive, and
            // without a current setup too: the thread this reload archived,
            // now or earlier, is restored whoever owns the slot.
            (ReloadRequest::Archive, Ok(_)) => {
                sessions.forget_thread_config(&thread_id);
                Ok(unarchive(
                    CodexThreadArchiveOutcome::Archived,
                    resume_params,
                ))
            }
            (ReloadRequest::Archive, Err(CodexResponseError::JsonRpc(refusal))) => Ok(unarchive(
                CodexThreadArchiveOutcome::Refused(refusal),
                resume_params,
            )),
            // No reply is not a refusal: the app-server may yet archive the
            // thread, or have done so already.
            (ReloadRequest::Archive, Err(CodexResponseError::Timeout(detail))) => Ok(unarchive(
                CodexThreadArchiveOutcome::Unanswered(detail),
                resume_params,
            )),
            (ReloadRequest::Unarchive(_), Ok(_)) => {
                // A thread that was archived is in nobody's memory.
                sessions.forget_thread_config(&thread_id);
                sessions.end_thread_reload(&thread_id);
                // Sent for a stopped setup too: the writer then loads the
                // thread for nobody, as a stop left it before reloads.
                Ok(CodexRuntimeCommand::ResumeThreadAfterReload {
                    session_id: session_id.clone(),
                    request_id: request_id.clone(),
                    resume_params,
                    load: load.clone(),
                })
            }
            // This reload archived the thread and could not restore it. It
            // stays marked, and the next prompt's reload restores it.
            (
                ReloadRequest::Unarchive(CodexThreadArchiveOutcome::Archived),
                Err(CodexResponseError::JsonRpc(detail)),
            ) => Err(CodexResponseError::JsonRpc(format!(
                "Codex archived the thread to reload its configuration and could not restore it: \
                 {detail}. Send the prompt again to retry"
            ))),
            // The archive may still take effect, and nothing shows the thread
            // left the app-server's memory. It stays marked: the archive is
            // undone when it is announced, or by the next prompt's reload.
            (
                ReloadRequest::Unarchive(CodexThreadArchiveOutcome::Unanswered(unanswered)),
                Err(CodexResponseError::JsonRpc(detail)),
            ) => Err(CodexResponseError::JsonRpc(format!(
                "Codex could not reload the thread to apply its new configuration \
                 (thread/archive: {unanswered}; thread/unarchive: {detail}). \
                 Send the prompt again to retry"
            ))),
            // Neither request was confirmed, so nothing shows the thread left
            // the app-server's memory, and a resume could join it as it was.
            (
                ReloadRequest::Unarchive(CodexThreadArchiveOutcome::Refused(refusal)),
                Err(CodexResponseError::JsonRpc(detail)),
            ) => {
                let nothing_archived = is_nothing_archived_refusal(&detail);
                if nothing_archived {
                    sessions.end_thread_reload(&thread_id);
                }
                let archive_error = CodexResponseError::JsonRpc(refusal);
                if nothing_archived && is_lost_codex_rollout_error(&archive_error) {
                    // The store held the thread neither live nor archived at
                    // those two moments. That is a lost thread, or one a
                    // restore still under way put back between them, so it
                    // proves no loss. The resume decides: a restored thread
                    // is out of memory and loads with its configuration, and
                    // a lost one is refused there and recovered as any other.
                    sessions.forget_thread_config(&thread_id);
                    // For a stopped setup too: the writer then loads the
                    // thread for nobody, if the store still has it.
                    Ok(CodexRuntimeCommand::ResumeThreadAfterReload {
                        session_id: session_id.clone(),
                        request_id: request_id.clone(),
                        resume_params,
                        load: load.clone(),
                    })
                } else {
                    Err(CodexResponseError::JsonRpc(format!(
                        "Codex could not reload the thread to apply its new configuration \
                         (thread/archive: {archive_error}; thread/unarchive: {detail}). \
                         Send the prompt again to retry"
                    )))
                }
            }
            (_, Err(err)) => Err(err),
        };
        let error = match next {
            Ok(command) => match input_tx.send(command) {
                Ok(()) => return, // The writer has the next step now.
                Err(err) => CodexResponseError::Transport(format!(
                    "failed to queue the next Codex thread reload step after {method}: {err}"
                )),
            },
            Err(err) => err,
        };
        if !current {
            return;
        }
        // Fail the newest parked turn explicitly; never resume without the
        // reload, which would report configuration the thread did not take.
        // The user message stays durable and the released slot permits a retry.
        if let CodexResponseError::Timeout(detail) = &error {
            // This short request deadline is not evidence that the shared server
            // is dead. Fail only its owning turn, even if the server was quiet.
            if let CodexThreadSetupAbort::Released {
                active_turn_generation,
            } = abort_shared_codex_thread_setup(&sessions, &session_id, &request_id)
            {
                fail_shared_codex_turn_without_runtime_exit(
                    &state,
                    &session_id,
                    &runtime_id,
                    active_turn_generation,
                    detail,
                    "Codex thread reload deadline",
                );
            }
        } else {
            handle_shared_codex_thread_setup_response_error_if_current(
                &sessions,
                &state,
                &runtime_id,
                &session_id,
                &request_id,
                CODEX_THREAD_RELOAD_REQUEST_TIMEOUT,
                error,
            );
        }
    });
    Ok(())
}
