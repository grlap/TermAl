// The writer's prompt and cancel commands. A prompt prepares the session
// (session_setup.rs), sets Kimi's effective mode, writes `session/prompt`
// and leaves a thread that waits for the reply, which ends the turn and
// settles the prompt's delivery. A cancel sends `session/cancel`. Also
// the in-flight flag a graceful stop waits on, and its grace period.
// New file, split from acp.rs.

use crate::acp::gemini_guards::GeminiPromptDiscovery;
use crate::acp::json_rpc::{
    acp_error_is_transport_failure, start_acp_json_rpc_request, start_gemini_prompt_request,
    wait_for_acp_json_rpc_response, write_acp_json_rpc_message,
};
use crate::acp::session_setup::{
    ACP_SESSION_SETUP_TIMEOUT, AcpEngramMcpSource, AcpSessionPurpose, PreparedAcpSession,
    prepare_acp_session_with_budget,
};
use crate::coordination::instructions::termal_root_mailbox_guidance;
use crate::delegation_mcp::TermalDelegationMcpStdioConfig;
use crate::kimi::{configure_kimi_mode, set_kimi_mode_gate_armed};
use crate::prompt_queue::PromptDeliveryOutcome;
use crate::runtime::{
    AcpPendingRequestMap, AcpPromptCommand, AcpRuntimeState, AcpTurnLifecycle, JSON_RPC_VERSION,
};
use crate::session::{AcpAgent, RuntimeToken};
use crate::state::AppState;
use crate::wire::SessionStatus;
use anyhow::Result;
use serde_json::json;
#[cfg(test)]
use std::collections::HashMap;
use std::io::Write;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::sync::{Condvar, LazyLock, mpsc};
use std::time::Duration;

pub(crate) const ACP_CANCEL_GRACE: Duration = Duration::from_secs(2);

pub(crate) fn handle_acp_prompt_command(
    writer: &mut impl Write,
    pending_requests: &AcpPendingRequestMap,
    state: &AppState,
    session_id: &str,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    turn_lifecycle: &AcpTurnLifecycle,
    runtime_token: &RuntimeToken,
    runtime_engram_mcp: Option<&TermalDelegationMcpStdioConfig>,
    agent: AcpAgent,
    command: AcpPromptCommand,
) -> Result<()> {
    // ACP's replies do not name their turn: the turn this prompt belongs to
    // is read now, as the runtime takes it up, and every delivery outcome
    // below names it. A Stop waits for this prompt to settle, so no later
    // turn starts before (prompt_delivery.rs).
    let delivery_turn = state.prompt_delivery_turn_of_runtime(session_id, runtime_token);
    // Taken before anything below can fail: a prompt that never reaches its
    // reply thread drops them here and leaves nothing behind for a later one.
    #[cfg(test)]
    let test_reply_hooks = take_test_acp_prompt_reply_hooks(turn_lifecycle);
    let reject_unsent = |err: &anyhow::Error| {
        state.note_prompt_delivery_outcome(
            session_id,
            delivery_turn,
            PromptDeliveryOutcome::Rejected(format!(
                "the {} ACP runtime failed before the prompt was written: {err:#}",
                agent.label()
            )),
        );
    };
    let discovery = if agent == AcpAgent::Gemini {
        Some(GeminiPromptDiscovery::begin(
            runtime_state,
            std::time::Instant::now() + ACP_SESSION_SETUP_TIMEOUT,
        ))
    } else {
        None
    };
    let PreparedAcpSession {
        external_id,
        gemini_config_generation,
    } = match prepare_acp_session_with_budget(
        writer,
        pending_requests,
        state,
        session_id,
        runtime_state,
        AcpEngramMcpSource::Runtime {
            token: runtime_token,
            engram: runtime_engram_mcp,
        },
        agent,
        &command,
        AcpSessionPurpose::Prompt,
        None,
        discovery.as_ref(),
    ) {
        Ok(prepared) => prepared,
        Err(err) => {
            set_acp_turn_active(turn_lifecycle, false);
            reject_unsent(&err);
            return Err(err);
        }
    };
    drop(discovery);

    // Kimi can retain any mode across continuation. Set the effective mode
    // before every prompt, including already-running sessions: `default` for
    // a read-only delegation child, the session's own `kimiMode` otherwise.
    if agent == AcpAgent::Kimi {
        set_kimi_mode_gate_armed(runtime_state, false);
        if let Err(err) = state.kimi_effective_mode(session_id).and_then(|mode| {
            configure_kimi_mode(writer, pending_requests, &external_id, mode).and_then(|config| {
                state.admit_kimi_thinking(
                    writer,
                    pending_requests,
                    session_id,
                    &external_id,
                    mode,
                    &config,
                    Some(runtime_token),
                )?;
                // The ACK is the most direct evidence of Kimi's mode, so
                // the displayed mode never lags behind what TermAl set.
                state.record_kimi_current_mode(session_id, runtime_token, mode.as_str())
            })
        }) {
            set_acp_turn_active(turn_lifecycle, false);
            reject_unsent(&err);
            return Err(err);
        }
        // The effective mode is acknowledged for this prompt: from here until
        // the prompt settles, a read-only child (always in `default`) reporting
        // a mode that does not ask is a violation.
        set_kimi_mode_gate_armed(runtime_state, true);
    }

    // Direct test/runtime callers may not pass through `deliver_turn_dispatch`;
    // publishing here is idempotent. Production publishes before channel
    // enqueue so stop cannot race this writer-side activation point.
    set_acp_turn_active(turn_lifecycle, true);
    // Host guidance is a separate wire-only content block, never task text.
    // A retained Gemini conversation can still be awaiting its first frame.
    let guidance_sent = runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned")
        .host_guidance_sent;
    let guidance_owed = gemini_config_generation.is_some()
        && state
            .gemini_conversation(session_id, &external_id)
            .is_some_and(|conversation| conversation.guidance_owed);
    let guidance = if !guidance_sent && (command.resume_session_id.is_none() || guidance_owed) {
        termal_root_mailbox_guidance(state, session_id)
    } else {
        None
    };
    let mut prompt_blocks = Vec::with_capacity(2);
    let observation_turn_generation = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner.find_session_index(session_id).and_then(|index| {
            let record = &inner.sessions[index];
            (record.runtime.matches_runtime_token(runtime_token)
                && record.session.status == SessionStatus::Active
                && !record.runtime_stop_in_progress)
                .then_some(record.active_turn_generation)
        })
    };
    runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned")
        .observation_turn_generation = observation_turn_generation;
    prompt_blocks.push(json!({"type": "text", "text": command.prompt}));
    if let Some(notice) = state.project_environment_notice(session_id) {
        prompt_blocks.push(json!({"type": "text", "text": notice}));
    }
    if let Some(guidance) = &guidance {
        prompt_blocks.push(json!({"type": "text", "text": guidance}));
    }
    let params = json!({ "sessionId": external_id, "prompt": prompt_blocks });
    let prompt_request = if let Some(generation) = gemini_config_generation {
        start_gemini_prompt_request(
            writer,
            pending_requests,
            state,
            session_id,
            runtime_state,
            runtime_token,
            &external_id,
            generation,
            command.resume_session_id.is_none(),
            guidance.is_some(),
            params,
        )
    } else {
        start_acp_json_rpc_request(writer, pending_requests, "session/prompt", params, agent)
    };
    let pending_prompt_request = match prompt_request {
        Ok(pending) => pending,
        Err(err) => {
            set_acp_turn_active(turn_lifecycle, false);
            if !acp_error_is_transport_failure(&err) {
                reject_unsent(&err);
                return Err(err);
            }
            // Part of the request may have reached the runtime: a receipted
            // prompt's delivery is unknown (prompt_delivery.rs).
            state.note_prompt_delivery_outcome(
                session_id,
                delivery_turn,
                PromptDeliveryOutcome::Ambiguous(format!(
                    "writing session/prompt to the {} ACP runtime failed: {err:#}",
                    agent.label()
                )),
            );
            return Err(err);
        }
    };

    if guidance.is_some() {
        runtime_state
            .lock()
            .expect("ACP runtime state mutex poisoned")
            .host_guidance_sent = true;
    }
    let pending_requests = pending_requests.clone();
    let wait_turn_lifecycle = turn_lifecycle.clone();
    let wait_state = state.clone();
    let wait_session_id = session_id.to_owned();
    let wait_runtime_token = runtime_token.clone();
    let wait_runtime_state = runtime_state.clone();
    std::thread::spawn(move || {
        // Declared first, so it is dropped after everything below has run.
        #[cfg(test)]
        let (_reply_done, reply_park) = test_reply_hooks.into_thread_parts();
        let result = wait_for_acp_json_rpc_response(
            &pending_requests,
            pending_prompt_request,
            "session/prompt",
            None,
            agent,
        );
        set_acp_turn_active(&wait_turn_lifecycle, false);
        #[cfg(test)]
        if let Some(park) = reply_park {
            park.park();
        }
        if agent == AcpAgent::Kimi {
            set_kimi_mode_gate_armed(&wait_runtime_state, false);
        }
        // ACP acknowledges a prompt only with its end-of-turn response: a
        // receipted prompt stays handing off until then, and a failed reply
        // leaves its delivery unknown. The outcome names the turn read when
        // the prompt was taken up, never the session's turn now
        // (prompt_delivery.rs).
        wait_state.note_prompt_delivery_outcome(
            &wait_session_id,
            delivery_turn,
            match &result {
                Ok(_) => PromptDeliveryOutcome::Accepted,
                Err(error) => PromptDeliveryOutcome::Ambiguous(format!(
                    "the {} ACP runtime's session/prompt reply failed: {error:#}",
                    agent.label()
                )),
            },
        );

        match result {
            Ok(_) => {
                if let Err(err) = wait_state
                    .finish_turn_ok_if_runtime_matches(&wait_session_id, &wait_runtime_token)
                {
                    eprintln!(
                        "runtime state warning> failed to finalize ACP turn for session `{}`: {err:#}",
                        wait_session_id
                    );
                }
            }
            Err(err) => {
                let _ = wait_state.handle_runtime_exit_if_matches(
                    &wait_session_id,
                    &wait_runtime_token,
                    Some(&format!(
                        "failed to communicate with {} ACP runtime: {err:#}",
                        agent.label()
                    )),
                );
            }
        }
    });

    Ok(())
}

/// Test-only signals for the thread that waits for a `session/prompt` reply.
/// The in-flight flag tells a graceful stop that the agent answered. It is
/// cleared before the thread records the delivery and ends the turn, so it
/// does not say that the thread's changes to the state are over.
///
/// A test registers them for a turn lifecycle. The next prompt on that
/// lifecycle takes them before it does anything that can fail, and hands
/// them to its reply thread; nothing stays registered after that. A
/// registration no prompt took is removed when the test drops its handle.
#[cfg(test)]
#[derive(Default)]
struct TestAcpPromptReplyHooks {
    done: Option<(u64, mpsc::Sender<TestAcpPromptReplyFinished>)>,
    park: Option<(u64, TestAcpPromptReplyPark)>,
}

#[cfg(test)]
impl TestAcpPromptReplyHooks {
    fn into_thread_parts(self) -> (TestAcpPromptReplyDone, Option<TestAcpPromptReplyPark>) {
        (
            TestAcpPromptReplyDone(self.done.map(|(_, done)| done)),
            self.park.map(|(_, park)| park),
        )
    }
}

#[cfg(test)]
static TEST_ACP_PROMPT_REPLY_HOOKS: LazyLock<Mutex<HashMap<usize, TestAcpPromptReplyHooks>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
static TEST_ACP_PROMPT_REPLY_REGISTRATION: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
fn test_acp_prompt_reply_key(turn_lifecycle: &AcpTurnLifecycle) -> usize {
    Arc::as_ptr(turn_lifecycle) as *const () as usize
}

#[cfg(test)]
fn take_test_acp_prompt_reply_hooks(turn_lifecycle: &AcpTurnLifecycle) -> TestAcpPromptReplyHooks {
    TEST_ACP_PROMPT_REPLY_HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&test_acp_prompt_reply_key(turn_lifecycle))
        .unwrap_or_default()
}

/// Test-only: the reply thread's own word that it has done everything it
/// will do, the end of the turn included. Only that thread's exit makes one,
/// so a test helper that hands one back cannot have gone on from the
/// in-flight flag alone.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct TestAcpPromptReplyFinished(());

/// Test-only: held by the reply thread. Its drop tells the test that
/// registered for it that the thread has done everything it will do.
#[cfg(test)]
struct TestAcpPromptReplyDone(Option<mpsc::Sender<TestAcpPromptReplyFinished>>);

#[cfg(test)]
impl Drop for TestAcpPromptReplyDone {
    fn drop(&mut self) {
        if let Some(done) = self.0.take() {
            let _ = done.send(TestAcpPromptReplyFinished(()));
        }
    }
}

/// Test-only: where a reply thread waits between clearing the in-flight flag
/// and ending the turn.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum TestAcpPromptReplyGate {
    Closed,
    Open,
    /// The thread waited out the shared deadlock guard and went on alone.
    GaveUp,
}

#[cfg(test)]
struct TestAcpPromptReplyPark {
    arrived: mpsc::Sender<()>,
    gate: Arc<(Mutex<TestAcpPromptReplyGate>, Condvar)>,
}

#[cfg(test)]
impl TestAcpPromptReplyPark {
    fn park(self) {
        let _ = self.arrived.send(());
        let (gate, changed) = &*self.gate;
        let gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The test opens the gate, also when it unwinds. Should it never do
        // so, this thread must not stay parked for good; it records that it
        // went on alone, and the test's release refuses that.
        let (mut gate, _) = changed
            .wait_timeout_while(gate, crate::TEST_PHASE_DEADLOCK_GUARD, |gate| {
                *gate == TestAcpPromptReplyGate::Closed
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *gate == TestAcpPromptReplyGate::Closed {
            *gate = TestAcpPromptReplyGate::GaveUp;
        }
    }
}

/// Test-only: the test's end of [`register_acp_prompt_reply_done`].
#[cfg(test)]
pub(crate) struct TestAcpPromptReplyDoneWait {
    key: usize,
    registration: u64,
    finished: mpsc::Receiver<TestAcpPromptReplyFinished>,
}

#[cfg(test)]
impl TestAcpPromptReplyDoneWait {
    /// Hears once, when the reply thread has finished.
    pub(crate) fn finished(&self) -> &mpsc::Receiver<TestAcpPromptReplyFinished> {
        &self.finished
    }
}

#[cfg(test)]
impl Drop for TestAcpPromptReplyDoneWait {
    fn drop(&mut self) {
        let mut hooks = TEST_ACP_PROMPT_REPLY_HOOKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = hooks.get_mut(&self.key)
            && entry
                .done
                .as_ref()
                .is_some_and(|(id, _)| *id == self.registration)
        {
            entry.done = None;
        }
    }
}

/// Test-only: the test's end of [`hold_acp_prompt_reply_before_turn_end`].
#[cfg(test)]
pub(crate) struct TestAcpPromptReplyHold {
    key: usize,
    registration: u64,
    parked: mpsc::Receiver<()>,
    gate: Arc<(Mutex<TestAcpPromptReplyGate>, Condvar)>,
}

#[cfg(test)]
impl TestAcpPromptReplyHold {
    /// Hears once, when the reply thread is parked.
    pub(crate) fn parked(&self) -> &mpsc::Receiver<()> {
        &self.parked
    }

    /// Lets the parked thread go on. Panics if the thread already went on
    /// alone: what the test observed while it believed the thread parked
    /// would prove nothing.
    #[track_caller]
    pub(crate) fn release(&self) {
        let (gate, changed) = &*self.gate;
        let mut gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            *gate == TestAcpPromptReplyGate::Closed,
            "the reply thread stopped waiting before the test released it"
        );
        *gate = TestAcpPromptReplyGate::Open;
        changed.notify_all();
    }
}

#[cfg(test)]
impl Drop for TestAcpPromptReplyHold {
    fn drop(&mut self) {
        {
            let mut hooks = TEST_ACP_PROMPT_REPLY_HOOKS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = hooks.get_mut(&self.key)
                && entry
                    .park
                    .as_ref()
                    .is_some_and(|(id, _)| *id == self.registration)
            {
                entry.park = None;
            }
        }
        // A test that unwinds must not leave the thread parked.
        let (gate, changed) = &*self.gate;
        let mut gate = gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *gate == TestAcpPromptReplyGate::Closed {
            *gate = TestAcpPromptReplyGate::Open;
            changed.notify_all();
        }
    }
}

/// Test-only: registers for the reply thread of the next prompt on
/// `turn_lifecycle`. The handle hears when that thread has finished, the end
/// of the turn included. Register before the prompt is written.
#[cfg(test)]
pub(crate) fn register_acp_prompt_reply_done(
    turn_lifecycle: &AcpTurnLifecycle,
) -> TestAcpPromptReplyDoneWait {
    let key = test_acp_prompt_reply_key(turn_lifecycle);
    let registration = TEST_ACP_PROMPT_REPLY_REGISTRATION.fetch_add(1, Ordering::SeqCst);
    let (done, finished) = mpsc::channel();
    TEST_ACP_PROMPT_REPLY_HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key)
        .or_default()
        .done = Some((registration, done));
    TestAcpPromptReplyDoneWait {
        key,
        registration,
        finished,
    }
}

/// Test-only: parks the reply thread of the next prompt on `turn_lifecycle`
/// between clearing the in-flight flag and ending the turn. The handle hears
/// when the thread is parked there and releases it.
#[cfg(test)]
pub(crate) fn hold_acp_prompt_reply_before_turn_end(
    turn_lifecycle: &AcpTurnLifecycle,
) -> TestAcpPromptReplyHold {
    let key = test_acp_prompt_reply_key(turn_lifecycle);
    let registration = TEST_ACP_PROMPT_REPLY_REGISTRATION.fetch_add(1, Ordering::SeqCst);
    let (arrived, parked) = mpsc::channel();
    let gate = Arc::new((Mutex::new(TestAcpPromptReplyGate::Closed), Condvar::new()));
    TEST_ACP_PROMPT_REPLY_HOOKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key)
        .or_default()
        .park = Some((
        registration,
        TestAcpPromptReplyPark {
            arrived,
            gate: gate.clone(),
        },
    ));
    TestAcpPromptReplyHold {
        key,
        registration,
        parked,
        gate,
    }
}

/// Sends the ACP `session/cancel` notification for the active external session.
/// The protocol does not acknowledge this notification; TermAl proves a clean
/// stop by observing the in-flight prompt settle before the grace deadline.
pub(crate) fn handle_acp_cancel_command(
    writer: &mut impl Write,
    runtime_state: &Arc<Mutex<AcpRuntimeState>>,
    agent: AcpAgent,
) -> Result<()> {
    let Some(external_session_id) = runtime_state
        .lock()
        .expect("ACP runtime state mutex poisoned")
        .current_session_id
        .clone()
    else {
        // A stop can race initialization or a naturally completed turn. With
        // no active external session there is nothing on the wire to cancel,
        // and failing the writer loop here would unnecessarily discard a
        // persisted session id that remains safe to resume.
        return Ok(());
    };
    write_acp_json_rpc_message(
        writer,
        &json!({
            "jsonrpc": JSON_RPC_VERSION,
            "method": "session/cancel",
            "params": { "sessionId": external_session_id },
        }),
        agent,
    )
}

/// Publishes the in-flight prompt state used by graceful cancellation.
pub(crate) fn set_acp_turn_active(turn_lifecycle: &AcpTurnLifecycle, active: bool) {
    let (active_lock, condvar) = &**turn_lifecycle;
    *active_lock
        .lock()
        .expect("ACP turn lifecycle mutex poisoned") = active;
    condvar.notify_all();
}

/// Waits for the current ACP prompt response to settle within a bounded grace.
pub(crate) fn wait_for_acp_turn_settle(
    turn_lifecycle: &AcpTurnLifecycle,
    timeout: Duration,
) -> bool {
    let (active_lock, condvar) = &**turn_lifecycle;
    let active = active_lock
        .lock()
        .expect("ACP turn lifecycle mutex poisoned");
    if !*active {
        return true;
    }
    let (active, _) = condvar
        .wait_timeout_while(active, timeout, |active| *active)
        .expect("ACP turn lifecycle mutex poisoned while waiting");
    !*active
}
