// Bounded, transient RUN-locator ingress for a previously observed
// launcher. Native thread/turn/item routing and the original check supply
// identity; output never starts/ends a check or supplies verification credit.
// All artifact/path validation stays in test_run/artifacts.rs.

use crate::api::run_blocking_api;
use crate::claude::EngramObservationProvenance;
use crate::codex::events::shared_codex_event_turn_id;
use crate::codex::shared_codex_session_thread_id;
use crate::codex::terminal_ownership::{
    CODEX_DEFERRED_TERMINAL_BYTES, CODEX_DEFERRED_TERMINAL_LIMIT,
    apply_owned_shared_codex_notification,
};
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_launcher_observation_worktree,
    engram_network_path, engram_observed_focused_launch, engram_truncate_utf8,
};
use crate::engram::declared_tests::engram_declared_start;
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::EngramHost;
use crate::engram::turn_checks::{
    ENGRAM_TURN_CHECK_LIMIT, EngramTurnCheck, engram_command_started_at,
    engram_command_write_places,
};
use crate::engram::unadmitted::runtime_observation_check_owner;
use crate::messages::{insert_message_on_record, message_index_on_record};
use crate::runtime::{CodexTurnState, SharedCodexSessionState, SharedCodexThreadMap};
use crate::session::{RuntimeToken, SessionRuntime};
use crate::state::{AppState, StateInner};
use crate::test_run::{
    LauncherOutputOwner, TEST_RUN_REGISTRATION_DURABILITY_BUDGET, TestRunCommandOrigin,
    TestRunObservedArtifact, current_typed_launch_turn, is_canonical_test_run_id,
    stale_typed_launch, test_run_runtime_identity,
};
use crate::test_run::{TEST_RUN_PATH_MAX_BYTES, test_run_display_path};
use crate::turns::{infer_command_output_language, shell_language, stamp_now};
use crate::wire::{Agent, ApiError, Author, CommandStatus, Message, SessionStatus};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Per attachment and turn. The shell inherits its commandExecution id from
/// Codex. Only a confirmed provider start makes that id usable at startup.
#[derive(Default)]
pub(crate) struct CodexLaunchCalls {
    active: HashSet<String>,
    changed: Arc<tokio::sync::Notify>,
    pub(crate) pending: Arc<Mutex<CodexLaunchQueue>>,
}

#[derive(Default)]
pub(crate) struct CodexLaunchQueue {
    frames: Vec<PendingLaunchFrame>,
    observation_bytes: usize,
    observation_count: usize,
    observation_overflow: bool,
    // This queue belongs to one request and thread. A provisional turn tag
    // is replay evidence, not the identity of a new launcher.
    streams: HashMap<Arc<str>, DeferredLaunchBudget>,
    // Preserve proof only for the original request after its ID-less close.
    pub(crate) closed_request: Option<String>,
    pub(crate) closed_at: Option<std::time::Instant>,
    pub(crate) closed_turn_duration_ms: Option<u64>,
}

#[derive(Default)]
struct DeferredLaunchBudget {
    bytes: usize,
    saved_start: bool,
    saved_terminals: usize,
    lost_output_tags: DeferredLossTags,
    lost_terminal_tags: DeferredLossTags,
}

#[derive(Default)]
struct DeferredLossTags {
    tags: HashSet<Option<String>>,
    saturated: bool,
}

impl DeferredLossTags {
    // Emit one ordered marker for each lost tag. Only loss beyond this
    // bounded history becomes ambiguous across turn tags.
    fn record(&mut self, tag_digest: &Option<String>) -> bool {
        if self.saturated || self.tags.contains(tag_digest) {
            return false;
        }
        if self.tags.len() < CODEX_DEFERRED_TERMINAL_LIMIT {
            self.tags.insert(tag_digest.clone());
        } else {
            self.saturated = true;
        }
        true
    }
}

impl CodexLaunchQueue {
    pub(crate) fn queued_execution_ids(&self) -> impl Iterator<Item = String> + '_ {
        self.frames
            .iter()
            .filter_map(|f| Some(f.original_start.as_ref()?.origin.execution_id()))
    }
}

struct PendingLaunchFrame {
    request: String,
    method: &'static str,
    frame: Value,
    dispatch_on_proof: bool,
    output_cut: bool,
    loss_route: Option<DeferredLossRoute>,
    loss_requires_unique: bool,
    lost_terminal_command: Option<String>,
    original_start: Option<Box<DeferredFocusedStart>>,
}

// Each synthetic marker shares its stream's item key. Retain fixed-size
// fingerprints for provider tags until proof supplies the actual identifiers.
struct DeferredLossRoute {
    item: Arc<str>,
    thread_digest: String,
    turn_digest: Option<String>,
}

impl DeferredLossRoute {
    fn replay_frame(&self, thread: Option<&str>, native: Option<&str>) -> Option<Value> {
        let thread = thread?;
        if sha256_hex(thread.as_bytes()) != self.thread_digest {
            return None;
        }
        let turn = match &self.turn_digest {
            Some(digest) if sha256_hex(native?.as_bytes()) == *digest => native,
            Some(_) => return None,
            None => None,
        };
        Some(json!({"params":{"threadId":thread,"turnId":turn,"itemId":self.item.as_ref()}}))
    }
}

impl PendingLaunchFrame {
    fn item_key(&self) -> Option<&str> {
        match &self.loss_route {
            Some(route) => Some(&route.item),
            None => launcher_frame_key(self.method, &self.frame),
        }
    }
}

#[cfg(test)]
#[test]
fn deferred_loss_marker_uses_remaining_space_and_replays_only_on_its_route() {
    let mut calls = CodexLaunchCalls::default();
    calls.pending.lock().unwrap().streams.insert(
        Arc::from("item"),
        DeferredLaunchBudget {
            bytes: CODEX_DEFERRED_TERMINAL_BYTES - 128,
            ..Default::default()
        },
    );
    let method = "item/commandExecution/outputDelta";
    let mut delta = json!({"params":{"threadId":"thread","turnId":"turn","itemId":"item","delta":"a".repeat(128)}});
    calls.defer("request", method, &delta, true, true, None);
    delta["params"]["delta"] = json!("b");
    calls.defer("request", method, &delta, true, true, None);
    let queue = calls.pending.lock().unwrap();
    assert_eq!(
        queue.frames.len(),
        1,
        "the remaining bytes went to the first loss marker"
    );
    let marker = queue.frames[0].loss_route.as_ref().unwrap();
    let replay = marker.replay_frame(Some("thread"), Some("turn")).unwrap();
    assert_eq!(launcher_frame_key(method, &replay), Some("item"));
    assert_eq!(shared_codex_event_turn_id(&replay), Some("turn"));
    assert!(marker.replay_frame(Some("thread"), Some("other")).is_none());
    assert!(marker.replay_frame(Some("other"), Some("turn")).is_none());
}

// Kept only on the original request. A later proof can select this start
// without borrowing the successor's grant, directory or timestamp.
pub(crate) struct DeferredFocusedStart {
    origin: TestRunCommandOrigin,
    command: EngramCheckCommand,
    worktree: PathBuf,
    started_at: String,
    card_time: String,
    preceding_message: Option<String>,
}

impl DeferredFocusedStart {
    fn capture(
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        generation: u64,
        key: &str,
        item: &Value,
        command: EngramCheckCommand,
    ) -> Option<Box<Self>> {
        let started_at = engram_command_started_at();
        let (origin, workdir, write_places, preceding_message) = {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let index = inner.find_session_index(session)?;
            let record = &inner.sessions[index];
            if !record.runtime.matches_runtime_token(runtime)
                || record.active_turn_generation != generation
            {
                return None;
            }
            let provenance = EngramObservationProvenance::Runtime {
                token: runtime.clone(),
                turn_generation: generation,
            };
            let mut start = (
                TestRunCommandOrigin::capture(&inner, index, &provenance, key),
                record.session.workdir.clone(),
                engram_command_write_places(record, key, item["cwd"].as_str()),
                record
                    .session
                    .messages
                    .last()
                    .map(|message| message.id().to_owned()),
            );
            start.0.track_deferred_start(&mut inner, Some(&command));
            start
        };
        let places = (!write_places.shell_lost).then_some(write_places.directories.as_slice());
        let credit_root = origin
            .source_root
            .as_ref()
            .map(|r| (FsPath::new(&r.root), r.common_dir_key.as_str()));
        if engram_declared_start(
            item["command"].as_str(),
            FsPath::new(&workdir),
            places,
            credit_root,
        )
        .0
        .is_some()
        {
            return None;
        }
        let tracked = origin.resolve_possible_launcher_roots(
            &command,
            FsPath::new(&workdir),
            write_places.possible_directories(),
        );
        let worktree = if let Some(target) = engram_launcher_observation_worktree(
            &command,
            FsPath::new(&workdir),
            places,
            origin.source_root.as_ref(),
        ) {
            origin.resolve_deferred_worktree(&target.root);
            target.root
        } else if tracked {
            // As on normal dispatch, keep the original interference through
            // turn proof. Empty placement cannot establish artifact custody.
            PathBuf::new()
        } else {
            return None;
        };
        Some(Box::new(Self {
            origin,
            command,
            worktree,
            started_at,
            card_time: stamp_now(),
            preceding_message,
        }))
    }

    fn confirm_closed(
        self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        key: &str,
        line: &str,
    ) -> Result<Option<CodexLauncherOutput>> {
        let execution = self.origin.execution_id();
        let generation = self.origin.turn_generation;
        {
            let inner = state.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                return Ok(None);
            };
            if !inner.sessions[index].runtime.matches_runtime_token(runtime)
                || inner.test_run_observations.contains_key(&execution)
            {
                return Ok(None);
            }
        }
        state.observe_test_command_start(
            self.origin,
            &self.command,
            &self.worktree,
            &self.started_at,
            None,
        );
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session) else {
            return Ok(None);
        };
        if !inner.sessions[index].runtime.matches_runtime_token(runtime) {
            return Ok(None);
        }
        let message_id = inner.next_message_id();
        let Some(output) = AppState::claim_focused_output(
            &mut inner,
            index,
            runtime,
            generation,
            key,
            line,
            &self.command,
            &message_id,
        ) else {
            return Ok(None);
        };
        let record = inner
            .session_mut_by_index(index)
            .expect("checked session index");
        let at = self
            .preceding_message
            .as_ref()
            .and_then(|id| message_index_on_record(record, id))
            .map_or(0, |n| n + 1);
        insert_message_on_record(
            record,
            at,
            Message::Command {
                id: message_id,
                timestamp: self.card_time,
                author: Author::Assistant,
                command: line.to_owned(),
                command_language: Some(shell_language().to_owned()),
                output: String::new(),
                output_language: infer_command_output_language(line).map(str::to_owned),
                status: CommandStatus::Running,
            },
        );
        state.commit_session_locked(&mut inner, session)?;
        Ok(Some(output))
    }
}

impl CodexLaunchCalls {
    pub(crate) fn defer(
        &mut self,
        request: &str,
        method: &str,
        frame: &Value,
        dispatch_on_proof: bool,
        admitted_item: bool,
        original_start: Option<Box<DeferredFocusedStart>>,
    ) {
        let method = match method {
            "item/started"
                if frame.pointer("/params/item/type") == Some(&json!("commandExecution")) =>
            {
                "item/started"
            }
            "item/completed"
                if frame.pointer("/params/item/type") == Some(&json!("commandExecution")) =>
            {
                "item/completed"
            }
            "item/commandExecution/outputDelta" => "item/commandExecution/outputDelta",
            "codex/event/item_completed" if dispatch_on_proof => "codex/event/item_completed",
            _ => return,
        };
        let mut pending = self.pending.lock().expect("Codex launch queue poisoned");
        let bytes = serde_json::to_vec(frame).map_or(usize::MAX, |encoded| encoded.len());
        let mut output_cut = false;
        let mut loss_route = None;
        let mut loss_requires_unique = false;
        let mut lost_terminal_command = None;
        let mut saved = None;
        let mut method = method;
        if dispatch_on_proof {
            let Some(key) = launcher_frame_key(method, frame) else {
                return;
            };
            let tag = shared_codex_event_turn_id(frame);
            // The live capture set already bounds admitted originals. A full
            // speculative table cannot close off their first buffered reply.
            if !admitted_item && pending.streams.len() >= 64 && !pending.streams.contains_key(key) {
                return;
            }
            let pending = &mut *pending;
            let item_key = pending
                .streams
                .get_key_value(key)
                .map(|(stored, _)| Arc::clone(stored))
                .unwrap_or_else(|| Arc::from(key));
            let budget = pending.streams.entry(Arc::clone(&item_key)).or_default();
            let item_ptr = if method == "codex/event/item_completed" {
                "/params/msg/item"
            } else {
                "/params/item"
            };
            let terminal = method.ends_with("completed")
                && frame.pointer(item_ptr).is_some_and(|item| {
                    EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished
                });
            // Each small frame pays for its envelope as well as its payload.
            // Reserve lifecycle slots only when the shared byte budget is
            // actually full; an unrelated terminal tag cannot claim one early.
            let charge = bytes.max(128);
            let full = charge > CODEX_DEFERRED_TERMINAL_BYTES - budget.bytes;
            let reserved = full
                && match method {
                    "item/started" => !std::mem::replace(&mut budget.saved_start, true),
                    _ if terminal && budget.saved_terminals < CODEX_DEFERRED_TERMINAL_LIMIT => {
                        budget.saved_terminals += 1;
                        true
                    }
                    _ => false,
                };
            if reserved {
                // Keep the real start and terminal even if all transient output
                // slots have been consumed. The locator reader itself refuses
                // snapshots above this size.
                if bytes > CODEX_DEFERRED_TERMINAL_BYTES {
                    let item = frame.pointer(item_ptr).unwrap();
                    let thread = shared_codex_session_thread_id(method, frame);
                    let mut compact = json!({"params":{"threadId":thread, "turnId":tag}});
                    let mut control = json!({});
                    for field in ["type", "id", "command", "cwd", "status", "exitCode"] {
                        if let Some(value) = item.get(field) {
                            control[field] = value.clone();
                        }
                    }
                    if let Some(body) = item["aggregatedOutput"].as_str() {
                        output_cut = body.len() > CODEX_LOCATOR_CHUNK_LIMIT;
                        control["aggregatedOutput"] = if output_cut {
                            json!(format!(
                                "{}\n[output truncated while awaiting turn confirmation]",
                                engram_truncate_utf8(body, CODEX_DEFERRED_TERMINAL_BYTES)
                            ))
                        } else {
                            json!(body)
                        };
                    }
                    if method == "codex/event/item_completed" {
                        compact["params"]["msg"] = json!({"item":control});
                    } else {
                        compact["params"]["item"] = control;
                    }
                    saved = Some(compact);
                }
            } else {
                // Deltas are chunks of a byte stream, not separate lines. A
                // packet split into many tiny pieces costs one replay slot.
                if method == "item/commandExecution/outputDelta"
                    && let Some(delta) = frame.pointer("/params/delta").and_then(Value::as_str)
                    && delta.len() <= CODEX_DEFERRED_TERMINAL_BYTES - budget.bytes
                    && let Some(last) = pending.frames.last_mut()
                    && last.dispatch_on_proof
                    && last.request == request
                    && last.method == method
                    && launcher_frame_key(method, &last.frame) == Some(key)
                    && shared_codex_event_turn_id(&last.frame) == tag
                    && let Some(Value::String(text)) = last.frame.pointer_mut("/params/delta")
                {
                    text.push_str(delta);
                    budget.bytes += delta.len();
                    return;
                }
                if full {
                    let losses = if terminal {
                        &mut budget.lost_terminal_tags
                    } else {
                        &mut budget.lost_output_tags
                    };
                    let tag_digest = tag.map(|id| sha256_hex(id.as_bytes()));
                    if !losses.record(&tag_digest) {
                        return;
                    }
                    output_cut = true;
                    loss_requires_unique = tag.is_none() && !losses.saturated;
                    if terminal && !losses.saturated {
                        let Some(command) = frame
                            .pointer(item_ptr)
                            .and_then(|item| item["command"].as_str())
                        else {
                            return;
                        };
                        lost_terminal_command = Some(sha256_hex(command.as_bytes()));
                    }
                    let Some(thread) = shared_codex_session_thread_id(method, frame) else {
                        return;
                    };
                    let route = DeferredLossRoute {
                        item: item_key,
                        thread_digest: sha256_hex(thread.as_bytes()),
                        turn_digest: tag_digest.filter(|_| !losses.saturated),
                    };
                    // A marker occupies a replay slot even though its original
                    // payload was discarded. Once full, only the reserved start
                    // can open another interval of loss markers for this item.
                    let marker_bytes = size_of::<PendingLaunchFrame>()
                        + request.len()
                        + route.thread_digest.len()
                        + route.turn_digest.as_ref().map_or(0, String::len)
                        + lost_terminal_command.as_ref().map_or(0, String::len);
                    budget.bytes = (budget.bytes + marker_bytes).min(CODEX_DEFERRED_TERMINAL_BYTES);
                    loss_route = Some(route);
                    saved = Some(Value::Null);
                    method = "item/commandExecution/outputDelta";
                } else {
                    budget.bytes += charge;
                }
            }
            // Replay applies a loss to the capture that exists at the marker's
            // position. A retained start can create a new capture, so losses
            // on its far side need their own markers, even for the same tag.
            if method == "item/started" {
                budget.lost_output_tags = DeferredLossTags::default();
                budget.lost_terminal_tags = DeferredLossTags::default();
            }
        } else {
            if pending.observation_overflow {
                return;
            }
            if pending.observation_count >= 64
                || bytes > CODEX_DEFERRED_TERMINAL_BYTES - pending.observation_bytes
            {
                pending.frames.retain(|f| f.dispatch_on_proof);
                pending.observation_overflow = true;
                return;
            }
            pending.observation_count += 1;
            pending.observation_bytes += bytes;
        }
        pending.frames.push(PendingLaunchFrame {
            request: request.to_owned(),
            method,
            frame: saved.unwrap_or_else(|| frame.clone()),
            dispatch_on_proof,
            output_cut,
            loss_route,
            loss_requires_unique,
            lost_terminal_command,
            original_start,
        });
    }

    pub(crate) fn observe(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        method: &str,
        frame: &Value,
    ) {
        if frame.pointer("/params/item/type").and_then(Value::as_str) == Some("commandExecution")
            && let Some(key) = frame
                .pointer("/params/item/id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 256)
        {
            match method {
                "item/started" if self.active.len() < 256 => {
                    self.active.insert(key.to_owned());
                    self.changed.notify_waiters();
                }
                "item/completed" => {
                    self.active.remove(key);
                }
                _ => {}
            }
        }
        state.observe_typed_codex_launcher_frame(session, runtime, generation, method, frame);
    }
}

fn launcher_frame_key<'a>(method: &str, frame: &'a Value) -> Option<&'a str> {
    let item = match method {
        "item/started" | "item/completed" => frame
            .pointer("/params/item")
            .filter(|item| item["type"] == "commandExecution")?,
        "codex/event/item_completed" => frame
            .pointer("/params/msg/item")
            .filter(|item| item["type"] == "CommandExecution")?,
        "item/commandExecution/outputDelta" => return frame.pointer("/params/itemId")?.as_str(),
        _ => return None,
    };
    item["id"].as_str()
}

impl SharedCodexSessionState {
    /// A tagged start cannot prove its own turn. Once part of this item's
    /// output is waiting on the handshake, its later output must wait in order.
    pub(crate) fn defer_unproven_launcher_frame(
        &mut self,
        method: &str,
        frame: &Value,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
    ) -> bool {
        let (Some(key), Some(thread), Some(generation)) = (
            launcher_frame_key(method, frame),
            shared_codex_session_thread_id(method, frame),
            self.active_turn_generation,
        ) else {
            return false;
        };
        if Some(thread) != self.thread_id.as_deref() {
            return false;
        }
        let queue = self
            .launch_calls
            .pending
            .lock()
            .expect("Codex launch queue poisoned");
        let request = if self.turn_started_before_response && self.turn_started {
            self.pending_turn_start_request_id.as_deref()
        } else {
            queue.closed_request.as_deref()
        };
        let Some(request) = request else { return false };
        let tag = shared_codex_event_turn_id(frame);
        let identity = |turn| (thread.to_owned(), turn, key.to_owned());
        let captures = &self.turn_state.launcher_output;
        if tag.is_some_and(|id| {
            captures.contains_key(&identity(CodexLauncherTurn::Native(id.to_owned())))
        }) {
            return false;
        }
        let launch = if method == "item/started"
            && tag.is_some()
            && self.turn_started_before_response
        {
            frame
                .pointer("/params/item/command")
                .and_then(Value::as_str)
                .and_then(|command| {
                    engram_observed_focused_launch(command, &EngramObservationProvenance::Ambient)
                })
        } else {
            None
        };
        let admitted_item = captures
            .get(&identity(CodexLauncherTurn::Generation(generation)))
            .is_some_and(CodexLauncherOutput::is_launch_only);
        let hold = if method == "item/started" {
            launch.is_some()
        } else {
            (tag.is_some() && admitted_item)
                || queue.frames.iter().any(|prior| {
                    prior.dispatch_on_proof
                        && prior.request == request
                        && prior.item_key() == Some(key)
                })
        };
        if hold {
            // A contradictory terminal cannot reserve the slot for the actual
            // command's disposition when its transient output is exhausted.
            if method.ends_with("completed") {
                let expected = queue
                    .frames
                    .iter()
                    .find(|f| {
                        f.dispatch_on_proof
                            && f.request == request
                            && f.method == "item/started"
                            && launcher_frame_key(f.method, &f.frame) == Some(key)
                            && shared_codex_event_turn_id(&f.frame) == tag
                    })
                    .and_then(|f| {
                        f.frame
                            .pointer("/params/item/command")
                            .and_then(Value::as_str)
                    })
                    .or_else(|| {
                        captures
                            .get(&identity(CodexLauncherTurn::Generation(generation)))
                            .and_then(CodexLauncherOutput::original_command)
                    });
                let command = frame
                    .pointer("/params/item/command")
                    .or_else(|| frame.pointer("/params/msg/item/command"))
                    .and_then(Value::as_str);
                if expected.is_some() && expected != command {
                    return true;
                }
            }
            let request = request.to_owned();
            drop(queue);
            let original = launch.and_then(|command| {
                DeferredFocusedStart::capture(
                    state,
                    session,
                    runtime,
                    generation,
                    key,
                    &frame["params"]["item"],
                    command,
                )
            });
            self.launch_calls
                .defer(&request, method, frame, true, admitted_item, original);
        }
        hold
    }
}

impl Drop for CodexLaunchCalls {
    fn drop(&mut self) {
        self.changed.notify_waiters();
    }
}

impl AppState {
    /// Take the process identity from the shell and the turn identity from the
    /// provider. A delayed process cannot inherit an ordinary successor's turn.
    pub(crate) async fn codex_launch_stamp_for_process(
        &self,
        session: &str,
        process: Option<(String, String)>,
    ) -> Result<Option<Uuid>, ApiError> {
        let (shared, token, generation) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &inner.sessions[index];
            if record.session.agent != Agent::Codex {
                return Ok(None);
            }
            // Programmatic ordinary registrations can supply only TermAl's
            // session and base URL, without an attached provider command.
            if process.is_none()
                && !inner.test_runs.typed_launch_turns.contains_key(session)
                && !matches!(&record.runtime, SessionRuntime::Codex(handle) if handle.shared_session.is_some())
            {
                return Ok(None);
            }
            let SessionRuntime::Codex(handle) = &record.runtime else {
                return Err(stale_typed_launch());
            };
            if record.runtime_stop_in_progress || record.session.status != SessionStatus::Active {
                return Err(stale_typed_launch());
            }
            let shared = handle
                .shared_session
                .as_ref()
                .ok_or_else(stale_typed_launch)?
                .runtime
                .sessions
                .clone();
            (
                shared,
                RuntimeToken::Codex(handle.runtime_id.clone()),
                record.active_turn_generation,
            )
        };
        let (thread, call) = process.ok_or_else(|| {
            ApiError::conflict(
                "Codex launcher startup requires the original command identity; no tests started",
            )
        })?;
        tokio::time::timeout(TEST_RUN_REGISTRATION_DURABILITY_BUDGET, async {
            loop {
                let shared = shared.clone();
                let state = self.clone();
                let (session, thread, call, token) = (
                    session.to_owned(),
                    thread.clone(),
                    call.clone(),
                    token.clone(),
                );
                let outcome = run_blocking_api(move || {
                    let sessions = shared.lock().expect("shared Codex session mutex poisoned");
                    let turn = sessions
                        .get(&session)
                        .filter(|turn| {
                            turn.thread_id.as_deref() == Some(&thread)
                                && turn.active_turn_generation == Some(generation)
                                && !turn.terminal_identity_unresolved
                        })
                        .ok_or_else(stale_typed_launch)?;
                    let inner = state.inner.lock().expect("state mutex poisoned");
                    let record = &inner.sessions[inner
                        .find_session_index(&session)
                        .ok_or_else(stale_typed_launch)?];
                    if record.runtime_stop_in_progress
                        || record.session.status != SessionStatus::Active
                        || record.active_turn_generation != generation
                        || !record.runtime.matches_runtime_token(&token)
                    {
                        return Err(stale_typed_launch());
                    }
                    if turn.turn_started
                        && !turn.turn_id_provisional
                        && turn.launch_calls.active.contains(&call)
                    {
                        let stamp = if inner.test_runs.typed_launch_turns.contains_key(&session) {
                            Some(
                                current_typed_launch_turn(&inner, &session)
                                    .ok_or_else(stale_typed_launch)?
                                    .stamp,
                            )
                        } else {
                            None
                        };
                        return Ok(std::ops::ControlFlow::Break(stamp));
                    }
                    Ok(std::ops::ControlFlow::Continue(
                        turn.launch_calls.changed.clone().notified_owned(),
                    ))
                })
                .await?;
                match outcome {
                    std::ops::ControlFlow::Break(stamp) => return Ok(stamp),
                    std::ops::ControlFlow::Continue(changed) => changed.await,
                }
            }
        })
        .await
        .map_err(|_| stale_typed_launch())?
    }
}

pub(crate) fn confirm_codex_launch_calls(
    state: &AppState,
    session: &str,
    runtime: &RuntimeToken,
    shared: &mut SharedCodexSessionState,
    request: &str,
    thread_sessions: &SharedCodexThreadMap,
) {
    if !shared.turn_started {
        return;
    }
    let queue = shared.launch_calls.pending.clone();
    let native = shared.turn_id.clone();
    replay_codex_launch_frames(
        state,
        session,
        runtime,
        shared,
        request,
        thread_sessions,
        &queue,
        native.as_deref(),
        shared.active_turn_generation,
        false,
    );
}

pub(crate) fn replay_codex_launch_frames(
    state: &AppState,
    session: &str,
    runtime: &RuntimeToken,
    shared: &mut SharedCodexSessionState,
    request: &str,
    thread_sessions: &SharedCodexThreadMap,
    queue: &Mutex<CodexLaunchQueue>,
    native: Option<&str>,
    generation: Option<u64>,
    closed: bool,
) {
    let pending = std::mem::take(&mut *queue.lock().expect("Codex launch queue poisoned"));
    if shared.terminal_identity_unresolved {
        return;
    }
    let mut lost_ends = HashMap::new();
    for mut candidate in pending.frames {
        if candidate.request != request {
            continue;
        }
        let loss_marker = candidate.loss_route.is_some();
        if let Some(route) = candidate.loss_route.take() {
            let Some(frame) = route.replay_frame(shared.thread_id.as_deref(), native) else {
                continue;
            };
            candidate.frame = frame;
        }
        if shared_codex_session_thread_id(candidate.method, &candidate.frame)
            != shared.thread_id.as_deref()
        {
            continue;
        }
        let tag = shared_codex_event_turn_id(&candidate.frame).map(str::to_owned);
        if tag.is_some() && tag.as_deref() != native {
            continue;
        }
        if !candidate.dispatch_on_proof {
            if !closed && tag.is_some() {
                shared.launch_calls.observe(
                    state,
                    session,
                    runtime,
                    generation,
                    candidate.method,
                    &candidate.frame,
                );
            }
            continue;
        }
        if closed && candidate.method == "item/started" {
            if let (Some(start), Some(tag), Some(closed_at)) = (
                candidate.original_start.take(),
                tag.as_deref(),
                pending.closed_at,
            ) && closed_at.elapsed() < TEST_RUN_REGISTRATION_DURABILITY_BUDGET
                && let Some(key) = launcher_frame_key(candidate.method, &candidate.frame)
                && let Some(command) = candidate
                    .frame
                    .pointer("/params/item/command")
                    .and_then(Value::as_str)
                && let Some(thread) = shared.thread_id.as_deref()
                && generation == Some(start.origin.turn_generation)
            {
                let id = (
                    thread.to_owned(),
                    CodexLauncherTurn::Native(tag.to_owned()),
                    key.to_owned(),
                );
                if let Some(existing) = shared.turn_state.launcher_output.get_mut(&id) {
                    if existing.original_command() != Some(command) {
                        existing.invalidate();
                    }
                } else if shared.turn_state.launcher_output.len() < ENGRAM_TURN_CHECK_LIMIT {
                    match start.confirm_closed(state, session, runtime, key, command) {
                        Ok(Some(capture)) => {
                            shared.turn_state.launcher_output.insert(id, capture);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            eprintln!("runtime state warning> historical Codex launcher: {error:#}")
                        }
                    }
                }
            }
            continue;
        }
        // The transcript may already belong to a successor. Only an existing
        // capture from this request's generation can receive a historical frame.
        // Turnless frames also need a single original execution across turns.
        if closed || tag.is_none() || candidate.loss_requires_unique {
            let Some((thread, key, turn)) = shared
                .thread_id
                .as_ref()
                .zip(launcher_frame_key(candidate.method, &candidate.frame))
                .and_then(|(thread, key)| {
                    Some((
                        thread,
                        key,
                        CodexLauncherTurn::from_active(native, generation)?,
                    ))
                })
            else {
                continue;
            };
            let Some((execution, _, original)) = shared
                .turn_state
                .launcher_output
                .get(&(thread.clone(), turn, key.to_owned()))
                .and_then(CodexLauncherOutput::launch_execution)
            else {
                continue;
            };
            if Some(original) != generation
                || ((candidate.loss_requires_unique || (tag.is_none() && !loss_marker))
                    && !state.unique_codex_launcher_execution(execution))
            {
                continue;
            }
            if tag.is_none()
                && let Some(id) = native
            {
                candidate.frame["params"]["turnId"] = json!(id);
            }
        }
        if !closed
            && let Some(start) = candidate.original_start.take()
            && generation == Some(start.origin.turn_generation)
            && shared.active_turn_generation == generation
            && shared.turn_started
            && !shared.turn_id_provisional
            && shared.turn_id.as_deref() == native
            && tag.is_some()
            && state.session_matches_runtime_token(session, runtime)
        {
            // Publish the original observed invocation before normal dispatch
            // creates its live card. Original-start dedup keeps this row.
            state.observe_test_command_start(
                start.origin,
                &start.command,
                &start.worktree,
                &start.started_at,
                None,
            );
        }
        if let Some(key) = launcher_frame_key(candidate.method, &candidate.frame)
            && candidate.output_cut
            && let Some(thread) = shared.thread_id.as_ref()
            && let Some(turn) = CodexLauncherTurn::from_active(native, generation)
        {
            let id = (thread.clone(), turn, key.to_owned());
            let capture = shared.turn_state.launcher_output.get_mut(&id);
            if let Some(fingerprint) = &candidate.lost_terminal_command {
                let Some(output) = capture.as_deref() else {
                    continue;
                };
                let Some((execution, _, original)) = output.launch_execution() else {
                    continue;
                };
                if Some(original) != generation
                    || output.reused_command()
                    || !output
                        .original_command()
                        .is_some_and(|c| sha256_hex(c.as_bytes()) == *fingerprint)
                {
                    continue;
                }
                // Only this execution owned a terminal at this position. A
                // later output gap cannot turn an earlier foreign end into its end.
                lost_ends.insert(id.clone(), execution.to_owned());
            }
            if let Some(output) = capture {
                if !loss_marker && output.is_launch_only() {
                    let item = candidate
                        .frame
                        .pointer("/params/item")
                        .or_else(|| candidate.frame.pointer("/params/msg/item"));
                    // A cut aggregate cannot corroborate a reused invocation.
                    // Discard the contradictory frame without changing its stream.
                    if output.reused_command()
                        || item.and_then(|i| i["command"].as_str()) != output.original_command()
                    {
                        continue;
                    }
                }
                output.invalidate();
            }
            state.invalidate_typed_codex_launcher_output(session, runtime, generation, key);
        }
        let provenance = (!closed
            && tag.is_some()
            && matches!(candidate.method, "item/started" | "item/completed"))
        .then_some(generation)
        .flatten()
        .map(|turn_generation| EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        });
        let previous = std::mem::replace(&mut shared.recorder.native_tool_provenance, provenance);
        let result = apply_owned_shared_codex_notification(
            candidate.method,
            &candidate.frame,
            state,
            session,
            runtime,
            thread_sessions,
            shared,
        );
        shared.recorder.native_tool_provenance = previous;
        if let Err(error) = result {
            eprintln!("runtime state warning> deferred Codex launcher: {error:#}");
        }
    }
    // A terminal can also exceed the reserved lifecycle capacity itself.
    // If proof did not deliver an authentic end, report loss of monitoring
    // for the exact capture instead of leaving its card Running.
    for (id, owner) in lost_ends {
        let Some((execution, card, original)) = shared
            .turn_state
            .launcher_output
            .get(&id)
            .and_then(CodexLauncherOutput::launch_execution)
        else {
            continue;
        };
        if execution != owner || Some(original) != generation {
            continue;
        }
        let reason =
            "Launcher completion could not be confirmed: pending turn output exceeded its limit.";
        let active = !closed
            && shared.turn_started
            && shared.active_turn_generation == generation
            && shared
                .recorder
                .command_messages
                .get(&id.2)
                .is_some_and(|current| current == card);
        let result = if active {
            let command = shared.turn_state.launcher_output[&id]
                .original_command()
                .expect("launch-only capture");
            state.upsert_command_message(session, card, command, reason, CommandStatus::Error)
        } else {
            state.finish_historical_command_message(session, card, reason, CommandStatus::Error)
        };
        if let Err(error) = result {
            eprintln!("runtime state warning> deferred Codex launcher: {error:#}");
        }
        state.finish_late_launcher_output(session, execution);
        shared.turn_state.launcher_output.remove(&id);
    }
}

impl CodexTurnState {
    /// Replace a temporary generation key only when the handshake proves the
    /// native turn. Late frames can then find the original stream after close.
    pub(crate) fn confirm_launcher_turn(
        &mut self,
        thread: Option<&str>,
        generation: Option<u64>,
        native: Option<&str>,
    ) {
        let (Some(thread), Some(generation), Some(native)) = (thread, generation, native) else {
            return;
        };
        let pending: Vec<_> = self
            .launcher_output
            .keys()
            .filter(|(t, turn, _)| {
                t == thread && *turn == CodexLauncherTurn::Generation(generation)
            })
            .cloned()
            .collect();
        for key in pending {
            let native_key = (
                key.0.clone(),
                CodexLauncherTurn::Native(native.to_owned()),
                key.2.clone(),
            );
            if let Some(conflicting) = self.launcher_output.get_mut(&native_key) {
                // Retain both output obligations for their original end or expiry.
                conflicting.invalidate();
                self.launcher_output
                    .get_mut(&key)
                    .expect("pending capture")
                    .invalidate();
            } else if let Some(original) = self.launcher_output.remove(&key) {
                self.launcher_output.insert(native_key, original);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum CodexLauncherTurn {
    Native(String),
    Generation(u64),
}

impl CodexLauncherTurn {
    pub(crate) fn from_active(id: Option<&str>, generation: Option<u64>) -> Option<Self> {
        id.map(|id| Self::Native(id.to_owned()))
            .or_else(|| generation.map(Self::Generation))
    }

    pub(crate) fn matches(&self, id: Option<&str>, generation: Option<u64>) -> bool {
        match self {
            Self::Native(original) => id == Some(original.as_str()),
            Self::Generation(original) => Some(*original) == generation,
        }
    }
}

pub(crate) struct CodexLauncherOutput {
    // Invalidating or dropping the item also retires its admission-only RUN.
    provisional_run: Option<Arc<TestRunObservedArtifact>>,
    start: CodexLauncherStart,
    capture: CodexLauncherLocator,
}

enum CodexLauncherStart {
    Measured(Box<EngramTurnCheck>),
    LaunchOnly {
        execution: String,
        command: String,
        generation: u64,
        message_id: String,
        reused_command: bool,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CodexLauncherLocator {
    line: String,
    skipping_line: bool,
    saw_run: bool,
    pub(crate) locator: Option<PathBuf>,
    pub(crate) invalid: bool,
}

impl CodexLauncherOutput {
    pub(crate) fn invalidate(&mut self) {
        self.provisional_run = None;
        self.capture.invalid = true;
    }

    fn offer_pending_run(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        key: &str,
    ) {
        if self.capture.invalid {
            self.invalidate();
            return;
        }
        if !self.capture.saw_run || self.provisional_run.is_some() {
            return;
        }
        let CodexLauncherStart::LaunchOnly {
            execution,
            command,
            generation,
            ..
        } = &self.start
        else {
            return;
        };
        if let Some(path) = &self.capture.locator {
            state.validate_test_command_artifact(
                session,
                &EngramObservationProvenance::Runtime {
                    token: runtime.clone(),
                    turn_generation: *generation,
                },
                key,
                command,
                &format!("RUN {}", test_run_display_path(path)),
                Some((execution, &mut self.provisional_run)),
            );
        }
    }

    pub(crate) fn same_start(&self, other: &Self) -> bool {
        match (&self.start, &other.start) {
            (CodexLauncherStart::Measured(a), CodexLauncherStart::Measured(b)) => {
                Self::same_check(a, b)
            }
            (
                CodexLauncherStart::LaunchOnly {
                    execution: a,
                    command: x,
                    ..
                },
                CodexLauncherStart::LaunchOnly {
                    execution: b,
                    command: y,
                    ..
                },
            ) => a == b && x == y,
            _ => false,
        }
    }

    pub(crate) fn launch_execution(&self) -> Option<(&str, &str, u64)> {
        match &self.start {
            CodexLauncherStart::LaunchOnly {
                execution,
                message_id,
                generation,
                ..
            } => Some((execution, message_id, *generation)),
            CodexLauncherStart::Measured(_) => None,
        }
    }

    fn same_check(a: &EngramTurnCheck, b: &EngramTurnCheck) -> bool {
        a.host_turn_ref == b.host_turn_ref
            && a.sequence == b.sequence
            && a.key == b.key
            && a.started_at == b.started_at
            && a.command == b.command
            && a.target.root == b.target.root
            && Arc::ptr_eq(&a.start_basis, &b.start_basis)
    }

    pub(crate) fn original_command(&self) -> Option<&str> {
        match &self.start {
            CodexLauncherStart::LaunchOnly { command, .. } => Some(command),
            CodexLauncherStart::Measured(_) => None,
        }
    }

    pub(crate) fn is_launch_only(&self) -> bool {
        matches!(self.start, CodexLauncherStart::LaunchOnly { .. })
    }

    fn reused_command(&self) -> bool {
        matches!(
            self.start,
            CodexLauncherStart::LaunchOnly {
                reused_command: true,
                ..
            }
        )
    }

    /// A provider can tag a delayed terminal with the successor turn. When
    /// both starts named the same command and item, the end needs a locator
    /// independently observed in this invocation's stream.
    pub(crate) fn reply_matches_launch(&self, item: &Value) -> bool {
        if !self.reused_command() {
            return true;
        }
        let Some(aggregate) = item.get("aggregatedOutput").and_then(Value::as_str) else {
            return false;
        };
        let mut stream = self.capture.clone();
        if stream.has_complete_run_directory() {
            stream.append("\n", false);
        }
        let mut reply = CodexLauncherLocator::default();
        reply.append(aggregate, false);
        reply.append("\n", false);
        !stream.invalid
            && !reply.invalid
            && stream
                .locator
                .as_deref()
                .and_then(FsPath::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(is_canonical_test_run_id)
            && stream.locator == reply.locator
    }

    pub(crate) fn observe_launch_only_reply(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        key: &str,
        item: &Value,
        finished: bool,
    ) {
        let CodexLauncherStart::LaunchOnly {
            execution,
            command,
            generation,
            ..
        } = &self.start
        else {
            return;
        };
        if item.get("status").and_then(Value::as_str) == Some("declined")
            || item.get("command").and_then(Value::as_str) != Some(command.as_str())
        {
            self.invalidate();
            return;
        }
        let turn_generation = *generation;
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        };
        {
            let inner = state.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                self.invalidate();
                return;
            };
            let record = &inner.sessions[index];
            if !record.runtime.matches_runtime_token(runtime)
                || AppState::launcher_outputs_for_tool_locked(&inner, index, &provenance, key, None)
                    .as_slice()
                    != std::slice::from_ref(execution)
            {
                self.invalidate();
                return;
            }
        }
        // A running aggregate is a separate snapshot. Its end is not a line
        // boundary in the delta stream. Only terminal output seals a final line.
        let aggregate = item
            .get("aggregatedOutput")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut snapshot = CodexLauncherLocator {
            locator: self.capture.locator.clone(),
            ..Default::default()
        };
        snapshot.append(aggregate, false);
        if finished {
            snapshot.append("\n", false);
        } else {
            // Some running snapshots omit the newline after the complete run
            // directory. A truncated path cannot identify a registered run.
            if snapshot.has_complete_run_directory() {
                snapshot.append("\n", false);
            }
        }
        self.capture.invalid |= snapshot.invalid;
        self.capture.saw_run |= snapshot.saw_run;
        self.capture.locator = snapshot.locator;
        if finished && self.capture.has_complete_run_directory() {
            self.capture.append("\n", false);
        }
        if self.capture.invalid {
            self.invalidate();
            return;
        }
        if !finished {
            self.offer_pending_run(state, session, runtime, key);
            return;
        }
        if let Some(path) = &self.capture.locator {
            state.observe_test_command_artifact(
                session,
                &provenance,
                key,
                command,
                &format!("RUN {}", test_run_display_path(path)),
                false,
            );
        }
    }
}

const CODEX_LOCATOR_CHUNK_LIMIT: usize = 256 * 1024;

impl CodexLauncherLocator {
    fn has_complete_run_directory(&self) -> bool {
        Self::line_locator(self.line.trim(), false)
            .as_deref()
            .and_then(FsPath::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(is_canonical_test_run_id)
    }

    fn line_locator(line: &str, initial_only: bool) -> Option<PathBuf> {
        line.strip_prefix("RUN ").map(PathBuf::from).or_else(|| {
            if initial_only {
                return None;
            }
            line.strip_prefix("STARTED ")
                .map(PathBuf::from)
                .or_else(|| {
                    let path = FsPath::new(line.strip_prefix("results: ")?);
                    (path.file_name()?.to_str()? == "results.json")
                        .then(|| path.parent().map(FsPath::to_path_buf))
                        .flatten()
                })
        })
    }

    pub(crate) fn append(&mut self, delta: &str, initial_only: bool) {
        if self.invalid {
            return;
        }
        if delta.len() > CODEX_LOCATOR_CHUNK_LIMIT {
            self.invalid = true;
            return;
        }
        for character in delta.chars() {
            if character == '\n' {
                if !self.skipping_line {
                    let line = self.line.trim();
                    let path = Self::line_locator(line, initial_only);
                    if let Some(path) = path {
                        if !path.is_absolute()
                            || path.to_string_lossy().len() > TEST_RUN_PATH_MAX_BYTES
                            || engram_network_path(&path.to_string_lossy())
                            || self
                                .locator
                                .as_ref()
                                .is_some_and(|previous| previous != &path)
                        {
                            self.invalid = true;
                        } else {
                            self.saw_run |= line.starts_with("RUN ");
                            self.locator = Some(path);
                        }
                    }
                }
                self.line.clear();
                self.skipping_line = false;
            } else if !self.skipping_line {
                if self.line.len() + character.len_utf8() > TEST_RUN_PATH_MAX_BYTES + 16 {
                    if self.line.starts_with("RUN ")
                        || (!initial_only
                            && (self.line.starts_with("STARTED ")
                                || self.line.starts_with("results: ")))
                    {
                        self.invalid = true;
                    }
                    self.line.clear();
                    self.skipping_line = true;
                } else {
                    self.line.push(character);
                }
            }
        }
    }
}

impl AppState {
    /// A turnless or successor-tagged end cannot disambiguate a reused native
    /// item ID, even if the older execution has already left the open map.
    pub(crate) fn unique_codex_launcher_execution(&self, execution: &str) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(original) = inner.test_run_observations.get(execution) else {
            return false;
        };
        !inner.test_run_observations.values().any(|row| {
            row.execution_id != execution
                && row.summary.owner_session_id == original.summary.owner_session_id
                && row.runtime_identity == original.runtime_identity
                && row.tool_identity == original.tool_identity
        })
    }

    /// An untagged terminal frame for a reused item cannot identify which card ended.
    pub(crate) fn codex_launcher_has_other_generation(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        key: &str,
        generation: u64,
    ) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session) else {
            return true;
        };
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: generation,
        };
        let runtime_identity = test_run_runtime_identity(&inner.sessions[index], &provenance);
        let tool = sha256_hex(key.as_bytes());
        inner.test_run_observations.values().any(|row| {
            row.summary.owner_session_id.as_deref() == Some(session)
                && row.runtime_identity == runtime_identity
                && row.tool_identity == tool
                && row.turn_generation != generation
        })
    }

    pub(crate) fn capture_codex_launcher_output(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        key: &str,
        original: Option<&str>,
        message_id: Option<&String>,
    ) -> Option<CodexLauncherOutput> {
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(session)?;
        let record = &inner.sessions[index];
        if record.runtime.runtime_token().as_ref() != Some(runtime)
            || generation != Some(record.active_turn_generation)
        {
            return None;
        }
        if !record.pending_launcher_outputs.is_empty()
            && let Some(command) = original
            && let Some(launch) =
                engram_observed_focused_launch(command, &EngramObservationProvenance::Ambient)
        {
            if let Some(capture) = Self::claim_focused_output(
                &mut inner,
                index,
                runtime,
                generation?,
                key,
                command,
                &launch,
                message_id?,
            ) {
                return Some(capture);
            }
        }
        let record = &inner.sessions[index];
        let turn = runtime_observation_check_owner(record)?;
        let mut checks =
            record.engram.active_turn_checks.iter().filter(|check| {
                check.key == key && check.host_turn_ref == turn && check.end.is_none()
            });
        let check = checks.next()?;
        if checks.next().is_some()
            || check.keyed_by_line
            || check.runtime_output_cut
            || !EngramHost::is_nonterminal_launcher_reply(
                &check.command.normalized,
                Some(EngramCommandExit::NotFinished),
            )
        {
            return None;
        }
        Some(CodexLauncherOutput {
            provisional_run: None,
            start: CodexLauncherStart::Measured(Box::new(check.clone())),
            capture: CodexLauncherLocator::default(),
        })
    }

    fn claim_focused_output(
        inner: &mut StateInner,
        index: usize,
        runtime: &RuntimeToken,
        generation: u64,
        key: &str,
        line: &str,
        launch: &EngramCheckCommand,
        message: &str,
    ) -> Option<CodexLauncherOutput> {
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation: generation,
        };
        let ids = Self::launcher_outputs_for_tool_locked(inner, index, &provenance, key, None);
        let [execution] = ids.as_slice() else {
            return None;
        };
        let row = inner.test_run_observations.get(execution)?;
        if !row.launch_only || row.command_fingerprint != EngramHost::check_fingerprint(launch) {
            return None;
        }
        let reused_command = inner.test_run_observations.values().any(|earlier| {
            earlier.turn_generation < row.turn_generation
                && earlier.summary.owner_session_id == row.summary.owner_session_id
                && earlier.runtime_identity == row.runtime_identity
                && earlier.tool_identity == row.tool_identity
                && earlier.command_fingerprint == row.command_fingerprint
        });
        inner.sessions[index]
            .pending_launcher_outputs
            .get_mut(execution)?
            .owner = LauncherOutputOwner::CodexItem;
        Some(CodexLauncherOutput {
            provisional_run: None,
            start: CodexLauncherStart::LaunchOnly {
                execution: execution.clone(),
                command: line.to_owned(),
                generation,
                message_id: message.to_owned(),
                reused_command,
            },
            capture: CodexLauncherLocator::default(),
        })
    }

    pub(crate) fn observe_codex_launcher_output(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        key: &str,
        output: &mut CodexLauncherOutput,
        delta: &str,
    ) {
        let had_run = output.capture.saw_run;
        output.capture.append(delta, false);
        if output.is_launch_only() {
            if output.capture.invalid || !had_run && output.capture.saw_run {
                output.offer_pending_run(self, session, runtime, key);
            }
            return;
        }
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                return;
            };
            let record = &mut inner.sessions[index];
            if record.runtime.runtime_token().as_ref() != Some(runtime)
                || generation != Some(record.active_turn_generation)
            {
                output.invalidate();
                return;
            }
            let CodexLauncherStart::Measured(start) = &output.start else {
                return;
            };
            let turn = runtime_observation_check_owner(record).map(str::to_owned);
            let Some(check) = record.engram.active_turn_checks.iter_mut().find(|check| {
                CodexLauncherOutput::same_check(start, check)
                    && check.end.is_none()
                    && turn.as_deref() == Some(check.host_turn_ref.as_str())
            }) else {
                return;
            };
            if output.capture.invalid {
                check.runtime_output_cut = true;
            }
            if check.runtime_output_cut {
                return;
            }
        }
        let (CodexLauncherStart::Measured(check), Some(path)) =
            (&output.start, output.capture.locator.as_ref())
        else {
            return;
        };
        self.observe_test_command_artifact(
            session,
            &EngramObservationProvenance::Ambient,
            &check.key,
            &check.command.normalized,
            &format!("RUN {}", test_run_display_path(path)),
            false,
        );
    }
}
