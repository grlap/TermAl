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
    apply_owned_shared_codex_notification, codex_turn_is_retired,
};
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_launcher_observation_worktree,
    engram_network_path, engram_observed_focused_launch,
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
    LauncherOutputOwner, SelectedLauncherEvidence, TEST_RUN_REGISTRATION_DURABILITY_BUDGET,
    TestRunCausalBinding, TestRunCommandObservation, TestRunCommandOrigin, TestRunObservedArtifact,
    TestRunRegistration, current_typed_launch_turn, is_canonical_test_run_id,
    is_selected_codex_full_command, is_selected_codex_launcher_command,
    parse_selected_launcher_command, recognized_selected_launcher_command,
    selected_codex_process_identity, stale_selected_launch, stale_typed_launch,
    test_run_runtime_identity, typed_registration_matches_observation,
};
use crate::test_run::{TEST_RUN_PATH_MAX_BYTES, test_run_display_path, test_run_path_key};
use crate::turns::{infer_command_output_language, shell_language, stamp_now};
use crate::wire::{Agent, ApiError, Author, CommandStatus, Message, SessionStatus};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Debug)]
struct ActiveCodexCommand {
    command: Option<String>,
    cwd: Option<String>,
    generation: Option<u64>,
    invalid: bool,
    alive: Arc<AtomicBool>,
    cancellation_proven: bool,
    cancellation_locator: Option<Arc<Mutex<CodexLauncherLocator>>>,
}

pub(crate) struct CodexCancellationCall {
    pub(crate) command: String,
    pub(crate) cwd: String,
    pub(crate) execution_id: String,
    locator: Option<Arc<Mutex<CodexLauncherLocator>>>,
    thread: String,
    turn: String,
    call: String,
    token: RuntimeToken,
    generation: u64,
    alive: Arc<AtomicBool>,
}

impl CodexCancellationCall {
    pub(crate) fn is_detached_full_start(&self) -> bool {
        self.locator.is_some()
    }

    pub(crate) fn shares_runtime(&self, other: &Self) -> bool {
        self.token == other.token
    }

    pub(crate) fn launcher_locator(&self) -> Result<Option<PathBuf>, ApiError> {
        let Some(capture) = &self.locator else {
            return Ok(None);
        };
        let capture = capture.lock().expect("cancellation locator mutex poisoned");
        if capture.invalid {
            return Err(ApiError::conflict(
                "original launcher RUN evidence is conflicting or incomplete",
            ));
        }
        Ok(capture.locator.clone())
    }

    /// An aggregate can arrive after the original command or turn has ended.
    /// The already captured native start supplies the identity for this read.
    pub(crate) fn observe_terminal(
        &self,
        runtime: &RuntimeToken,
        thread: &str,
        turn: &str,
        item: &Value,
    ) {
        if &self.token != runtime
            || self.thread != thread
            || self.turn != turn
            || item.get("id").and_then(Value::as_str) != Some(self.call.as_str())
        {
            return;
        }
        let Some(capture) = &self.locator else {
            return;
        };
        let mut capture = capture.lock().expect("cancellation locator mutex poisoned");
        if item.get("command").and_then(Value::as_str) != Some(self.command.as_str())
            || item
                .get("cwd")
                .and_then(Value::as_str)
                .map(test_run_path_key)
                != Some(test_run_path_key(&self.cwd))
            || !matches!(
                EngramHost::codex_command_exit(item),
                EngramCommandExit::Code(0) | EngramCommandExit::ReportedSuccess
            )
        {
            capture.invalid = true;
            return;
        }
        if let Some(aggregate) = item.get("aggregatedOutput").and_then(Value::as_str) {
            let mut terminal = CodexLauncherLocator::default();
            terminal.append(aggregate, true);
            terminal.append("\n", true);
            if terminal.invalid {
                capture.invalid = true;
            } else if let Some(path) = terminal.locator {
                if capture.locator.as_ref().is_some_and(|prior| prior != &path) {
                    capture.invalid = true;
                } else {
                    capture.locator = Some(path);
                    capture.saw_run = true;
                    capture.line.clear();
                }
            }
        }
    }

    pub(crate) fn is_live(&self, inner: &StateInner, session: &str) -> bool {
        self.alive.load(Ordering::Acquire)
            && inner
                .find_session_index(session)
                .map(|index| &inner.sessions[index])
                .is_some_and(|record| {
                    record.session.status == SessionStatus::Active
                        && !record.runtime_stop_in_progress
                        && record.active_turn_generation == self.generation
                        && record.runtime.matches_runtime_token(&self.token)
                })
    }
}

impl Drop for ActiveCodexCommand {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug)]
struct RetiredCodexCommand {
    command: Option<String>,
    cwd: Option<String>,
    generation: Option<u64>,
    selected: bool,
    settled_execution_id: Option<String>,
    settled_locator_key: Option<String>,
}

const CODEX_RETIRED_CALL_LIMIT: usize = 256;

/// Per attachment and turn. The shell inherits its commandExecution id from
/// Codex. Only a confirmed provider start makes that id usable at startup.
#[derive(Default)]
pub(crate) struct CodexLaunchCalls {
    active: HashMap<String, ActiveCodexCommand>,
    retired: HashMap<String, RetiredCodexCommand>,
    retired_selected_overflow_generation: Option<u64>,
    #[cfg(test)]
    retired_limit_override: Option<usize>,
    handled_earlier_locators: HashSet<(String, String)>,
    changed: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    pub(crate) cancellation_start_wait: Arc<tokio::sync::Notify>,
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
    provisional_retired: Option<(u64, String)>,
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
                    let mut compact =
                        json!({"method": method, "params":{"threadId":thread, "turnId":tag}});
                    let mut control = json!({});
                    for field in ["type", "id", "command", "cwd", "status", "exitCode"] {
                        if let Some(value) = item.get(field) {
                            control[field] = value.clone();
                        }
                    }
                    if let Some(body) = item["aggregatedOutput"].as_str() {
                        output_cut = body.len() > CODEX_LOCATOR_CHUNK_LIMIT;
                        control["aggregatedOutput"] = if output_cut {
                            json!("[output truncated while awaiting turn confirmation]")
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

    fn active_generation_command(&self, key: &str, generation: u64) -> Option<&str> {
        let active = self.active.get(key)?;
        if active.invalid
            || active.generation != Some(generation)
            || !active.alive.load(Ordering::Acquire)
        {
            return None;
        }
        active.command.as_deref()
    }

    fn retired_limit(&self) -> usize {
        #[cfg(test)]
        if let Some(limit) = self.retired_limit_override {
            return limit;
        }
        CODEX_RETIRED_CALL_LIMIT
    }

    #[cfg(test)]
    pub(crate) fn set_retired_limit_for_test(&mut self, limit: usize) {
        self.retired_limit_override = Some(limit);
    }

    fn retired_generation_command(&self, key: &str, generation: u64) -> Option<&str> {
        let retired = self.retired.get(key)?;
        (retired.generation == Some(generation))
            .then(|| retired.command.as_deref())
            .flatten()
    }

    pub(crate) fn record_active_start(
        &mut self,
        generation: Option<u64>,
        item: &Value,
        native_turn_proven: bool,
    ) {
        let Some(key) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            return;
        };
        let command = item
            .get("command")
            .and_then(Value::as_str)
            .filter(|text| text.len() <= 8192)
            .map(str::to_owned);
        let cwd = item
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| {
                FsPath::new(cwd).is_absolute()
                    && cwd.len() <= TEST_RUN_PATH_MAX_BYTES
                    && !engram_network_path(cwd)
            })
            .map(str::to_owned);
        if let Some(prior) = self.active.get_mut(key) {
            if prior.command != command || prior.cwd != cwd || prior.generation != generation {
                prior.invalid = true;
                prior.alive.store(false, Ordering::Release);
                if let Some(capture) = &prior.cancellation_locator {
                    capture
                        .lock()
                        .expect("cancellation locator mutex poisoned")
                        .invalid = true;
                }
            } else {
                prior.cancellation_proven |= native_turn_proven;
            }
            self.changed.notify_waiters();
        } else if generation.is_some()
            && (self
                .retired
                .get(key)
                .is_some_and(|retired| retired.generation == generation)
                || (self.retired_selected_overflow_generation == generation
                    && command
                        .as_deref()
                        .is_none_or(is_selected_codex_launcher_command)))
        {
            self.changed.notify_waiters();
        } else if self.active.len() < 256 {
            let cancellation_locator = command
                .as_deref()
                .filter(|_| cfg!(windows))
                .and_then(EngramHost::recognized_check)
                .filter(|command| {
                    command.simple
                        && EngramHost::is_full_launcher(command)
                        && EngramHost::is_launch_only(command, EngramCommandExit::Code(0))
                })
                .map(|_| Arc::new(Mutex::new(CodexLauncherLocator::default())));
            self.active.insert(
                key.to_owned(),
                ActiveCodexCommand {
                    command,
                    cwd,
                    generation,
                    invalid: false,
                    alive: Arc::new(AtomicBool::new(true)),
                    cancellation_proven: native_turn_proven,
                    cancellation_locator,
                },
            );
            self.changed.notify_waiters();
        }
    }

    /// Record the initial RUN locator for an observed detached FULL, even
    /// when the command does not have an Engram check or a selected wake.
    fn observe_cancellation_locator(&mut self, key: &str, generation: Option<u64>, delta: &str) {
        if let Some(active) = self.active.get(key)
            && !active.invalid
            && active.cancellation_proven
            && active.generation == generation
            && let Some(locator) = &active.cancellation_locator
        {
            let mut locator = locator.lock().expect("cancellation locator mutex poisoned");
            locator.append(delta, true);
        }
    }

    pub(crate) fn observe(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        method: &str,
        frame: &Value,
        retire_completions: bool,
    ) {
        if method == "item/commandExecution/outputDelta"
            && let (Some(key), Some(delta)) = (
                frame.pointer("/params/itemId").and_then(Value::as_str),
                frame.pointer("/params/delta").and_then(Value::as_str),
            )
        {
            self.observe_cancellation_locator(key, generation, delta);
        }
        let item = match method {
            "item/started" | "item/completed" => frame.pointer("/params/item").filter(|item| {
                item.get("type").and_then(Value::as_str) == Some("commandExecution")
            }),
            "codex/event/item_completed" => frame.pointer("/params/msg/item").filter(|item| {
                item.get("type").and_then(Value::as_str) == Some("CommandExecution")
            }),
            _ => None,
        };
        if let Some(item) = item {
            match method {
                "item/started" => self.record_active_start(generation, item, true),
                "item/completed" | "codex/event/item_completed" if retire_completions => {
                    if let Some(key) = item
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && s.len() <= 256)
                    {
                        self.retire_active_terminal_item(key, generation, item, false);
                    }
                }
                _ => {}
            }
        }
        state.observe_typed_codex_launcher_frame(session, runtime, generation, method, frame);
    }

    fn item_cwd_mismatches(active_cwd: Option<&str>, item: &Value) -> bool {
        let Some(active) = active_cwd else {
            return false;
        };
        let Some(completed) = item.get("cwd").and_then(Value::as_str) else {
            return false;
        };
        test_run_path_key(active) != test_run_path_key(completed)
    }

    pub(crate) fn active_call_mismatches_item(
        &self,
        key: &str,
        generation: Option<u64>,
        item: &Value,
    ) -> bool {
        let item_command = item.get("command").and_then(Value::as_str);
        if let Some(entry) = self.active.get(key) {
            return entry.generation == generation
                && !entry.invalid
                && (item_command.is_some_and(|completed| {
                    entry
                        .command
                        .as_deref()
                        .is_some_and(|active| active != completed)
                }) || Self::item_cwd_mismatches(entry.cwd.as_deref(), item));
        }
        self.retired.get(key).is_some_and(|entry| {
            entry.generation == generation
                && (item_command.is_some_and(|completed| {
                    entry
                        .command
                        .as_deref()
                        .is_some_and(|retired| retired != completed)
                }) || Self::item_cwd_mismatches(entry.cwd.as_deref(), item))
        })
    }

    pub(crate) fn retire_active_terminal_item(
        &mut self,
        key: &str,
        generation: Option<u64>,
        item: &Value,
        provisional: bool,
    ) {
        self.retire_active_terminal_item_with_settlement(
            key,
            generation,
            item,
            None,
            None,
            provisional,
        );
    }

    pub(crate) fn retire_active_terminal_item_with_settlement(
        &mut self,
        key: &str,
        generation: Option<u64>,
        item: &Value,
        settled_execution_id: Option<String>,
        settled_locator_key: Option<String>,
        provisional: bool,
    ) {
        if EngramHost::codex_command_exit(item) == EngramCommandExit::NotFinished {
            return;
        }
        let item_command = item.get("command").and_then(Value::as_str);
        let matches = self.active.get(key).is_some_and(|entry| {
            entry.generation == generation
                && match (entry.command.as_deref(), item_command) {
                    (Some(active), Some(completed)) => active == completed,
                    _ => true,
                }
                && !Self::item_cwd_mismatches(entry.cwd.as_deref(), item)
        });
        if matches && let Some(removed) = self.active.remove(key) {
            let selected = removed
                .command
                .as_deref()
                .is_some_and(is_selected_codex_launcher_command);
            let limit = self.retired_limit();
            if self.retired.len() < limit || self.retired.contains_key(key) {
                self.retired.insert(
                    key.to_owned(),
                    RetiredCodexCommand {
                        command: removed.command.clone(),
                        cwd: removed.cwd.clone(),
                        generation: removed.generation,
                        selected,
                        settled_execution_id,
                        settled_locator_key,
                    },
                );
            } else {
                if selected && removed.generation.is_some() {
                    self.retired_selected_overflow_generation = removed.generation;
                }
                if provisional
                    && let (Some(turn_gen), Some(cmd)) =
                        (removed.generation, removed.command.clone())
                {
                    let mut pending = self.pending.lock().expect("Codex launch queue poisoned");
                    if pending.streams.len() < 64 || pending.streams.contains_key(key) {
                        let item_key = pending
                            .streams
                            .get_key_value(key)
                            .map(|(stored, _)| Arc::clone(stored))
                            .unwrap_or_else(|| Arc::from(key));
                        pending
                            .streams
                            .entry(item_key)
                            .or_default()
                            .provisional_retired = Some((turn_gen, cmd));
                    }
                }
            }
            self.changed.notify_waiters();
        }
    }

    pub(crate) fn current_call_state(
        &self,
        key: &str,
        generation: Option<u64>,
    ) -> (bool, bool, bool) {
        if let Some(entry) = self.active.get(key)
            && entry.generation == generation
            && !entry.invalid
            && entry.alive.load(Ordering::Acquire)
        {
            return (
                true,
                entry
                    .command
                    .as_deref()
                    .is_some_and(is_selected_codex_launcher_command),
                false,
            );
        }
        if let Some(entry) = self.retired.get(key)
            && entry.generation == generation
        {
            return (true, entry.selected, true);
        }
        (false, false, false)
    }

    pub(crate) fn record_handled_earlier_terminal(&mut self, key: &str, locator_key: &str) {
        if self.handled_earlier_locators.len() < 256 {
            self.handled_earlier_locators
                .insert((key.to_owned(), locator_key.to_owned()));
        }
    }

    pub(crate) fn has_handled_earlier_terminal(&self, key: &str, locator_key: &str) -> bool {
        self.handled_earlier_locators
            .contains(&(key.to_owned(), locator_key.to_owned()))
    }

    pub(crate) fn retired_matches_current_settlement(
        &self,
        key: &str,
        generation: Option<u64>,
        execution_id: Option<&str>,
        locator_key: Option<&str>,
    ) -> bool {
        self.retired.get(key).is_some_and(|entry| {
            entry.generation == generation
                && (execution_id.is_none()
                    || entry.settled_execution_id.is_none()
                    || entry.settled_execution_id.as_deref() == execution_id)
                && (locator_key.is_none()
                    || entry.settled_locator_key.is_none()
                    || entry.settled_locator_key.as_deref() == locator_key)
        })
    }

    #[cfg(test)]
    pub(crate) fn has_active_call(&self, key: &str) -> bool {
        self.active.contains_key(key)
    }

    #[cfg(test)]
    pub(crate) fn has_waiter(&self) -> bool {
        Arc::strong_count(&self.changed) > 1
    }

    #[cfg(test)]
    pub(crate) fn active_command(&self, key: &str) -> Option<&str> {
        self.active
            .get(key)
            .and_then(|entry| entry.command.as_deref())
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

/// Outcome of pre-adoption provisional launcher-frame handling.
pub(crate) enum DeferUnprovenLauncherFrame {
    /// Frame is not held by a provisional handshake; caller proceeds with normal dispatch.
    NotDeferred,
    /// Frame was queued in `launch_calls.pending` for replay on turn proof; caller returns.
    Deferred,
    /// Frame contradicted the provisional turn's expected command and was dropped without
    /// queuing; caller must not forward it.
    DroppedContradiction,
    /// Finished selected FULL terminal handled before provisional turn adoption.
    /// When `strict_drop` is true (command contradicted the provisional turn's
    /// expected command or carried a retired turn tag in the pre-adoption
    /// window), caller settles only an exact-locator `MatchedOpen` earlier FULL
    /// and never forwards or adopts its tag. When `strict_drop` is false
    /// (unretired tag in the pre-adoption window), caller settles `MatchedOpen`
    /// or drops `AlreadyHandledEarlier` without adopting the tag and otherwise
    /// proceeds with normal dispatch.
    EarlierSelectedFull {
        key: String,
        generation: u64,
        strict_drop: bool,
    },
}

impl SharedCodexSessionState {
    fn selected_turn_confirmed(&self) -> bool {
        self.turn_started && !self.turn_id_provisional && !self.turn_started_before_response
    }

    /// A tagged start cannot prove its own turn. Once part of this item's
    /// output is waiting on the handshake, its later output must wait in order.
    pub(crate) fn defer_unproven_launcher_frame(
        &mut self,
        method: &str,
        frame: &Value,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
    ) -> DeferUnprovenLauncherFrame {
        let (Some(key), Some(thread), Some(generation)) = (
            launcher_frame_key(method, frame),
            shared_codex_session_thread_id(method, frame),
            self.active_turn_generation,
        ) else {
            return DeferUnprovenLauncherFrame::NotDeferred;
        };
        if Some(thread) != self.thread_id.as_deref() {
            return DeferUnprovenLauncherFrame::NotDeferred;
        }
        let queue = self
            .launch_calls
            .pending
            .lock()
            .expect("Codex launch queue poisoned");
        let provisional_turn =
            (self.turn_started_before_response || self.turn_id_provisional) && self.turn_started;
        let request = if provisional_turn {
            self.pending_turn_start_request_id.as_deref()
        } else {
            queue.closed_request.as_deref()
        };
        let Some(request) = request else {
            return DeferUnprovenLauncherFrame::NotDeferred;
        };
        let tag = shared_codex_event_turn_id(frame);
        let frame_item = match method {
            "item/completed" => frame.pointer("/params/item"),
            "codex/event/item_completed" => frame.pointer("/params/msg/item"),
            _ => None,
        };
        let frame_command = frame_item
            .and_then(|item| item.get("command"))
            .and_then(Value::as_str);
        let is_finished_selected_full = method.ends_with("completed")
            && frame_command.is_some_and(is_selected_codex_full_command)
            && frame_item.is_some_and(|item| {
                EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished
            });
        let identity = |turn| (thread.to_owned(), turn, key.to_owned());
        let captures = &self.turn_state.launcher_output;
        if !(provisional_turn && is_finished_selected_full)
            && tag.is_some_and(|id| {
                captures.contains_key(&identity(CodexLauncherTurn::Native(id.to_owned())))
            })
        {
            return DeferUnprovenLauncherFrame::NotDeferred;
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
        let selected_start = launch.is_none()
            && method == "item/started"
            && tag.is_some()
            && provisional_turn
            && frame
                .pointer("/params/item/command")
                .and_then(Value::as_str)
                .is_some_and(is_selected_codex_launcher_command);
        let admitted_item = captures
            .get(&identity(CodexLauncherTurn::Generation(generation)))
            .is_some_and(CodexLauncherOutput::is_launch_only);
        let active_cmd = (provisional_turn && tag.is_some() && method.ends_with("completed"))
            .then(|| self.launch_calls.active_generation_command(key, generation))
            .flatten();
        let active_selected_cmd =
            active_cmd.filter(|command| is_selected_codex_launcher_command(command));
        let admitted_selected =
            active_selected_cmd.is_some_and(|expected| Some(expected) == frame_command);
        let active_selected_contradiction =
            active_selected_cmd.is_some_and(|expected| Some(expected) != frame_command);
        let active_ordinary_contradicts_selected_full = active_cmd.is_some()
            && active_selected_cmd.is_none()
            && active_cmd != frame_command
            && frame_command.is_some_and(is_selected_codex_full_command);
        let retired_cmd = (provisional_turn
            && tag.is_some()
            && method.ends_with("completed")
            && active_cmd.is_none()
            && frame_command.is_some_and(is_selected_codex_full_command))
        .then(|| {
            self.launch_calls
                .retired_generation_command(key, generation)
                .or_else(|| {
                    queue
                        .streams
                        .get(key)
                        .and_then(|budget| budget.provisional_retired.as_ref())
                        .filter(|(turn_gen, _)| *turn_gen == generation)
                        .map(|(_, cmd)| cmd.as_str())
                })
        })
        .flatten();
        let retired_contradicts_selected_full =
            retired_cmd.is_some() && retired_cmd != frame_command;
        let hold = if method == "item/started" {
            launch.is_some() || selected_start
        } else {
            (tag.is_some() && admitted_item)
                || admitted_selected
                || active_selected_contradiction
                || active_ordinary_contradicts_selected_full
                || retired_contradicts_selected_full
                || queue.frames.iter().any(|prior| {
                    prior.dispatch_on_proof
                        && prior.request == request
                        && prior.item_key() == Some(key)
                        && (admitted_item || !prior.method.ends_with("completed"))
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
                    })
                    .or(active_cmd)
                    .or_else(|| {
                        retired_contradicts_selected_full
                            .then_some(retired_cmd)
                            .flatten()
                    });
                if expected.is_some() && expected != frame_command {
                    return if is_finished_selected_full {
                        DeferUnprovenLauncherFrame::EarlierSelectedFull {
                            key: key.to_owned(),
                            generation,
                            strict_drop: true,
                        }
                    } else {
                        DeferUnprovenLauncherFrame::DroppedContradiction
                    };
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
            self.launch_calls.defer(
                &request,
                method,
                frame,
                true,
                admitted_item || admitted_selected,
                original,
            );
            return DeferUnprovenLauncherFrame::Deferred;
        }
        if provisional_turn && self.turn_id.is_none() && tag.is_some() && is_finished_selected_full
        {
            return DeferUnprovenLauncherFrame::EarlierSelectedFull {
                key: key.to_owned(),
                generation,
                strict_drop: tag.is_some_and(|id| codex_turn_is_retired(self, id)),
            };
        }
        DeferUnprovenLauncherFrame::NotDeferred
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
                        && turn
                            .launch_calls
                            .active
                            .get(&call)
                            .is_some_and(|entry| !entry.invalid)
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
                    let mut changed = Box::pin(turn.launch_calls.changed.clone().notified_owned());
                    changed.as_mut().enable();
                    Ok(std::ops::ControlFlow::Continue(changed))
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

    /// Resolve the confirmed active Codex command for an explicitly selected
    /// causal launch (`--request-message-id`). Always locks `shared.sessions`
    /// before `state.inner` and refuses unrecognized or mismatched commands
    /// immediately before any stage starts.
    pub(crate) async fn codex_selected_launch_for_process(
        &self,
        session: &str,
        selector: &str,
        process: Option<(String, String)>,
    ) -> Result<Option<SelectedLauncherEvidence>, ApiError> {
        let Some((thread, call)) = process else {
            return Ok(None);
        };
        let (shared, token, generation, runner_creation_id) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let index = inner
                .find_session_index(session)
                .ok_or_else(|| ApiError::not_found("session not found"))?;
            let record = &inner.sessions[index];
            if record.session.agent != Agent::Codex {
                return Err(ApiError::conflict(
                    "Codex launch headers require a Codex session; no tests started",
                ));
            }
            let SessionRuntime::Codex(handle) = &record.runtime else {
                return Err(stale_selected_launch());
            };
            if record.runtime_stop_in_progress || record.session.status != SessionStatus::Active {
                return Err(stale_selected_launch());
            }
            let shared = handle
                .shared_session
                .as_ref()
                .ok_or_else(stale_selected_launch)?
                .runtime
                .sessions
                .clone();
            (
                shared,
                RuntimeToken::Codex(handle.runtime_id.clone()),
                record.active_turn_generation,
                record.federation_native_creation_id.clone(),
            )
        };
        tokio::time::timeout(TEST_RUN_REGISTRATION_DURABILITY_BUDGET, async {
            loop {
                let shared = shared.clone();
                let state = self.clone();
                let (session, selector, thread, call, token, runner_creation_id) = (
                    session.to_owned(),
                    selector.to_owned(),
                    thread.clone(),
                    call.clone(),
                    token.clone(),
                    runner_creation_id.clone(),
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
                        .ok_or_else(stale_selected_launch)?;
                    let inner = state.inner.lock().expect("state mutex poisoned");
                    let index = inner
                        .find_session_index(&session)
                        .ok_or_else(stale_selected_launch)?;
                    let record = &inner.sessions[index];
                    if record.runtime_stop_in_progress
                        || record.session.status != SessionStatus::Active
                        || record.active_turn_generation != generation
                        || !record.runtime.matches_runtime_token(&token)
                        || record.federation_native_creation_id != runner_creation_id
                    {
                        return Err(stale_selected_launch());
                    }
                    if turn.selected_turn_confirmed() {
                        if let Some(active) = turn.launch_calls.active.get(&call) {
                            if active.invalid || active.generation != Some(generation) {
                                return Err(stale_selected_launch());
                            }
                            let raw_command = active.command.as_deref().ok_or_else(|| {
                                ApiError::conflict(
                                    "original Codex command text is unavailable; no tests started",
                                )
                            })?;
                            let cwd = active.cwd.as_deref().ok_or_else(|| {
                                ApiError::conflict(
                                    "original Codex command cwd is unavailable; no tests started",
                                )
                            })?;
                            let command = recognized_selected_launcher_command(raw_command)
                                .ok_or_else(|| {
                                    ApiError::conflict(
                                        "selected launcher command is not recognized for native completion; no tests started",
                                    )
                                })?;
                            let spec = parse_selected_launcher_command(&command, &selector)
                                .ok_or_else(|| {
                                    ApiError::conflict(
                                        "selected launcher command differs from its requested selector or supported form; no tests started",
                                    )
                                })?;
                            let origin = TestRunCommandOrigin::capture(
                                &inner,
                                index,
                                &EngramObservationProvenance::Runtime {
                                    token: token.clone(),
                                    turn_generation: generation,
                                },
                                &call,
                            );
                            let execution_id = origin.execution_id();
                            let fingerprint = EngramHost::check_fingerprint(&command);
                            if !inner.test_run_observations.get(&execution_id).is_some_and(
                                |row| {
                                    row.runtime_identity.is_some()
                                        && row.summary.ended_at.is_none()
                                        && row.declared_native.is_none()
                                        && row.summary.owner_session_id.as_deref()
                                            == Some(session.as_str())
                                        && row.summary.project_id == record.session.project_id
                                        && row.command_fingerprint == fingerprint
                                },
                            ) {
                                return Err(ApiError::conflict(
                                    "original provider observation for selected launch is unavailable; no tests started",
                                ));
                            }
                            return Ok(std::ops::ControlFlow::Break(SelectedLauncherEvidence {
                                binding: TestRunCausalBinding::SelectedLaunch {
                                    execution_id,
                                    process_identity: Some(selected_codex_process_identity(
                                        &thread, &call,
                                    )),
                                },
                                runtime: token,
                                generation,
                                runner_creation_id,
                                command,
                                cwd: cwd.to_owned(),
                                spec,
                                alive: Arc::clone(&active.alive),
                            }));
                        } else {
                            if turn
                                .launch_calls
                                .retired
                                .get(&call)
                                .is_some_and(|retired| retired.generation == Some(generation))
                                || turn.launch_calls.retired_selected_overflow_generation
                                    == Some(generation)
                            {
                                return Err(stale_selected_launch());
                            }
                            let execution_id = TestRunCommandOrigin::capture(
                                &inner,
                                index,
                                &EngramObservationProvenance::Runtime {
                                    token: token.clone(),
                                    turn_generation: generation,
                                },
                                &call,
                            )
                            .execution_id();
                            if inner
                                .test_run_observations
                                .get(&execution_id)
                                .is_some_and(|row| {
                                    row.summary.ended_at.is_some() || row.summary.interrupted
                                })
                            {
                                return Err(stale_selected_launch());
                            }
                        }
                    }
                    let mut changed = Box::pin(turn.launch_calls.changed.clone().notified_owned());
                    changed.as_mut().enable();
                    Ok(std::ops::ControlFlow::Continue(changed))
                })
                .await?;
                match outcome {
                    std::ops::ControlFlow::Break(evidence) => return Ok(Some(evidence)),
                    std::ops::ControlFlow::Continue(changed) => changed.await,
                }
            }
        })
        .await
        .map_err(|_| {
            ApiError::conflict(
                "original Codex command observation for selected launch is unavailable; no tests started",
            )
        })?
    }

    /// Whether an in-flight `SelectedLaunch` registration still belongs to its
    /// live active Codex command (locking `shared.sessions` before `state.inner`).
    pub(crate) fn selected_launch_is_live(
        &self,
        session: &str,
        expected: &TestRunRegistration,
        process: Option<&(String, String)>,
    ) -> bool {
        let Some((thread, call)) = process else {
            return false;
        };
        let Some(TestRunCausalBinding::SelectedLaunch {
            execution_id,
            process_identity: Some(expected_process),
        }) = expected.causal_binding.as_ref()
        else {
            return false;
        };
        if !expected.typed_launch_admitted
            || selected_codex_process_identity(thread, call) != *expected_process
        {
            return false;
        }
        let Some((shared, token, generation)) = ({
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner.find_session_index(session).and_then(|index| {
                let record = &inner.sessions[index];
                if record.session.agent != Agent::Codex
                    || record.runtime_stop_in_progress
                    || record.session.status != SessionStatus::Active
                {
                    return None;
                }
                let SessionRuntime::Codex(handle) = &record.runtime else {
                    return None;
                };
                let shared = handle.shared_session.as_ref()?.runtime.sessions.clone();
                Some((
                    shared,
                    RuntimeToken::Codex(handle.runtime_id.clone()),
                    record.active_turn_generation,
                ))
            })
        }) else {
            return false;
        };
        let sessions = shared.lock().expect("shared Codex session mutex poisoned");
        let Some(turn) = sessions.get(session).filter(|turn| {
            turn.thread_id.as_deref() == Some(thread.as_str())
                && turn.active_turn_generation == Some(generation)
                && !turn.terminal_identity_unresolved
                && turn.selected_turn_confirmed()
        }) else {
            return false;
        };
        if !turn.launch_calls.active.get(call).is_some_and(|entry| {
            !entry.invalid
                && entry.generation == Some(generation)
                && entry.alive.load(Ordering::Acquire)
        }) {
            return false;
        }
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session) else {
            return false;
        };
        let record = &inner.sessions[index];
        if record.runtime_stop_in_progress
            || record.session.status != SessionStatus::Active
            || record.active_turn_generation != generation
            || !record.runtime.matches_runtime_token(&token)
        {
            return false;
        }
        let live_execution_id = TestRunCommandOrigin::capture(
            &inner,
            index,
            &EngramObservationProvenance::Runtime {
                token,
                turn_generation: generation,
            },
            call,
        )
        .execution_id();
        live_execution_id == *execution_id
            && inner
                .test_run_observations
                .get(execution_id)
                .is_some_and(|row| typed_registration_matches_observation(expected, row))
    }
}

impl AppState {
    /// Select a live provider invocation. Headers select an observation; they
    /// cannot create one. This path does not attach a test or a causal request.
    pub(crate) async fn codex_cancellation_call(
        &self,
        session: String,
        thread: String,
        call: String,
    ) -> Result<CodexCancellationCall, ApiError> {
        let unavailable = || ApiError::conflict("live Codex cancellation evidence is unavailable");
        let (shared, token, generation) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let record = inner
                .find_session_index(&session)
                .map(|index| &inner.sessions[index])
                .ok_or_else(unavailable)?;
            let SessionRuntime::Codex(handle) = &record.runtime else {
                return Err(unavailable());
            };
            let shared = handle.shared_session.as_ref().ok_or_else(unavailable)?;
            (
                shared.runtime.sessions.clone(),
                RuntimeToken::Codex(handle.runtime_id.clone()),
                record.active_turn_generation,
            )
        };
        tokio::time::timeout(TEST_RUN_REGISTRATION_DURABILITY_BUDGET, async {
            loop {
                let shared = shared.clone();
                let state = self.clone();
                let (session, thread, call, token) =
                    (session.clone(), thread.clone(), call.clone(), token.clone());
                let outcome = run_blocking_api(move || {
                    let sessions = shared.lock().expect("shared Codex session mutex poisoned");
                    let turn = sessions
                        .get(&session)
                        .filter(|turn| {
                            turn.thread_id.as_deref() == Some(thread.as_str())
                                && turn.active_turn_generation == Some(generation)
                                && !turn.terminal_identity_unresolved
                        })
                        .ok_or_else(unavailable)?;
                    let inner = state.inner.lock().expect("state mutex poisoned");
                    let index = inner.find_session_index(&session).ok_or_else(unavailable)?;
                    let record = &inner.sessions[index];
                    if record.session.status != SessionStatus::Active
                        || record.runtime_stop_in_progress
                        || record.active_turn_generation != generation
                        || !record.runtime.matches_runtime_token(&token)
                    {
                        return Err(unavailable());
                    }
                    if turn.selected_turn_confirmed()
                        && let Some(native_turn) = turn.turn_id.as_ref()
                        && let Some(active) = turn.launch_calls.active.get(&call)
                    {
                        if active.invalid || active.generation != Some(generation) {
                            return Err(unavailable());
                        }
                        let command = active.command.clone().ok_or_else(unavailable)?;
                        let cwd = active.cwd.clone().ok_or_else(unavailable)?;
                        if active.cancellation_proven {
                            let execution_id = TestRunCommandOrigin::capture(
                                &inner,
                                index,
                                &EngramObservationProvenance::Runtime {
                                    token: token.clone(),
                                    turn_generation: generation,
                                },
                                &call,
                            )
                            .execution_id();
                            return Ok(std::ops::ControlFlow::Break(CodexCancellationCall {
                                command,
                                cwd,
                                execution_id,
                                locator: active.cancellation_locator.clone(),
                                thread,
                                turn: native_turn.clone(),
                                call,
                                token,
                                generation,
                                alive: active.alive.clone(),
                            }));
                        }
                    }
                    // Startup uses this only after worker readiness. Wait for
                    // provider start proof, independently of any RUN output.
                    let mut changed = Box::pin(turn.launch_calls.changed.clone().notified_owned());
                    changed.as_mut().enable();
                    #[cfg(test)]
                    turn.launch_calls.cancellation_start_wait.notify_one();
                    Ok(std::ops::ControlFlow::Continue(changed))
                })
                .await?;
                match outcome {
                    std::ops::ControlFlow::Break(proof) => return Ok(proof),
                    std::ops::ControlFlow::Continue(changed) => changed.await,
                }
            }
        })
        .await
        .map_err(|_| unavailable())?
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
    shared.launch_calls.changed.notify_waiters();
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
        let deferred_earlier_completed = !closed
            && candidate.dispatch_on_proof
            && !loss_marker
            && candidate.original_start.is_none()
            && candidate.method.ends_with("completed")
            && tag.is_some()
            && tag.as_deref() != native
            && candidate
                .frame
                .pointer("/params/item/command")
                .or_else(|| candidate.frame.pointer("/params/msg/item/command"))
                .and_then(Value::as_str)
                .is_some_and(is_selected_codex_full_command);
        if tag.is_some() && tag.as_deref() != native && !deferred_earlier_completed {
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
                    true,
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
        let mut foreground_turnless_unique = false;
        // The transcript may already belong to a successor. Only an existing
        // capture from this request's generation can receive a historical frame.
        // Turnless frames also need a single original execution across turns,
        // except a confirmed open foreground selected start whose queued
        // turnless terminal matches the live active call.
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
            if let Some((execution, _, original)) = shared
                .turn_state
                .launcher_output
                .get(&(thread.clone(), turn, key.to_owned()))
                .and_then(CodexLauncherOutput::launch_execution)
            {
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
            } else if !closed
                && tag.is_none()
                && !candidate.loss_requires_unique
                && candidate.method.ends_with("completed")
                && let Some(turn_gen) = generation
                && shared.active_turn_generation == Some(turn_gen)
                && shared.selected_turn_confirmed()
                && shared.turn_id.as_deref() == native
                && shared.launch_calls.current_call_state(key, Some(turn_gen))
                    == (true, true, false)
                && let Some(item) = candidate
                    .frame
                    .pointer("/params/item")
                    .or_else(|| candidate.frame.pointer("/params/msg/item"))
                && !shared
                    .launch_calls
                    .active_call_mismatches_item(key, Some(turn_gen), item)
                && EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished
            {
                // Keep the frame turnless so reused-item ambiguity still runs
                // through `classify_codex_reused_terminal`; when no earlier
                // generation exists on this key, scope settlement directly to
                // the confirmed generation.
                foreground_turnless_unique =
                    !state.codex_launcher_has_other_generation(session, runtime, key, turn_gen);
            } else {
                continue;
            }
        }
        if !closed
            && let Some(start) = candidate.original_start.take()
            && generation == Some(start.origin.turn_generation)
            && shared.active_turn_generation == generation
            && shared.selected_turn_confirmed()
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
        if !deferred_earlier_completed
            && let Some(key) = launcher_frame_key(candidate.method, &candidate.frame)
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
        if deferred_earlier_completed && candidate.output_cut {
            // Truncated >256 KiB output cannot establish locator ownership or
            // supply artifact evidence; preserve method and control fields only.
            let item_ptr = if candidate.method == "codex/event/item_completed" {
                "/params/msg/item"
            } else {
                "/params/item"
            };
            if let Some(item) = candidate
                .frame
                .pointer_mut(item_ptr)
                .and_then(Value::as_object_mut)
            {
                item.remove("aggregatedOutput");
            }
        }
        let provenance = (!closed
            && !deferred_earlier_completed
            && ((tag.is_some() && matches!(candidate.method, "item/started" | "item/completed"))
                || (foreground_turnless_unique
                    && matches!(
                        candidate.method,
                        "item/completed" | "codex/event/item_completed"
                    ))))
        .then_some(generation)
        .flatten()
        .map(|turn_generation| EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        });
        let reported_provenance = (!closed
            && !deferred_earlier_completed
            && ((tag.is_some()
                && matches!(
                    candidate.method,
                    "item/started" | "item/completed" | "codex/event/item_completed"
                ))
                || (foreground_turnless_unique
                    && matches!(
                        candidate.method,
                        "item/completed" | "codex/event/item_completed"
                    ))))
        .then_some(generation)
        .flatten()
        .map(|turn_generation| EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        });
        let previous = std::mem::replace(&mut shared.recorder.native_tool_provenance, provenance);
        let previous_reported_provenance = std::mem::replace(
            &mut shared.recorder.reported_start_provenance,
            reported_provenance,
        );
        let previous_reported_runtime = std::mem::replace(
            &mut shared.recorder.reported_start_runtime,
            Some(runtime.clone()),
        );
        let result = apply_owned_shared_codex_notification(
            candidate.method,
            &candidate.frame,
            state,
            session,
            runtime,
            thread_sessions,
            shared,
        );
        shared.recorder.reported_start_runtime = previous_reported_runtime;
        shared.recorder.reported_start_provenance = previous_reported_provenance;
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

    pub(crate) fn observed_stream_locator(&self) -> Option<PathBuf> {
        let mut stream = self.capture.clone();
        if stream.has_complete_run_directory() {
            stream.append("\n", false);
        }
        (!stream.invalid)
            .then_some(stream.locator)
            .flatten()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_canonical_test_run_id)
            })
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
        #[cfg(test)]
        BEFORE_LAUNCH_ONLY_OBSERVE_HOOK.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(key);
            }
        });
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

#[cfg(test)]
thread_local! {
    static BEFORE_LAUNCH_ONLY_OBSERVE_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_before_launch_only_observe_hook(hook: Option<Box<dyn FnMut(&str)>>) {
    BEFORE_LAUNCH_ONLY_OBSERVE_HOOK.with(|slot| *slot.borrow_mut() = hook);
}

#[cfg(test)]
pub(crate) fn run_before_launch_only_observe_hook(key: &str) {
    BEFORE_LAUNCH_ONLY_OBSERVE_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(key);
        }
    });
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

pub(super) fn codex_reply_run_locator(item: &Value) -> Option<PathBuf> {
    codex_reply_locator(item, false)
}

pub(super) fn codex_reply_exact_run_locator(item: &Value) -> Option<PathBuf> {
    codex_reply_locator(item, true)
}

fn codex_reply_locator(item: &Value, initial_only: bool) -> Option<PathBuf> {
    let aggregate = item.get("aggregatedOutput").and_then(Value::as_str)?;
    let mut reply = CodexLauncherLocator::default();
    reply.append(aggregate, initial_only);
    reply.append("\n", initial_only);
    (!reply.invalid)
        .then_some(reply.locator)
        .flatten()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_canonical_test_run_id)
        })
}

impl AppState {
    /// A turnless or successor-tagged end cannot disambiguate a reused native
    /// item ID, even if the older execution has already left the open map.
    pub(crate) fn unique_codex_launcher_execution(&self, execution: &str) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let Some(original) = inner.test_run_observations.get(execution) else {
            return false;
        };
        let bucket = (
            original.summary.owner_session_id.clone(),
            original.runtime_identity.clone(),
            original.tool_identity.clone(),
        );
        let collides = |row: &TestRunCommandObservation| {
            row.execution_id != execution
                && row.summary.owner_session_id == bucket.0
                && row.runtime_identity == bucket.1
                && row.tool_identity == bucket.2
        };
        !inner
            .test_run_observations
            .index()
            .runtime_tool(&bucket)
            .filter_map(|key| inner.test_run_observations.get(key))
            .any(collides)
            && !inner
                .test_run_compacted
                .index()
                .runtime_tool(&bucket)
                .filter_map(|key| inner.test_run_compacted.get(key))
                .flat_map(|compacted| compacted.observations.iter())
                .any(collides)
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
        let bucket = (
            Some(session.to_owned()),
            test_run_runtime_identity(&inner.sessions[index], &provenance),
            sha256_hex(key.as_bytes()),
        );
        let matches_other = |row: &TestRunCommandObservation| {
            row.summary.owner_session_id == bucket.0
                && row.runtime_identity == bucket.1
                && row.tool_identity == bucket.2
                && row.turn_generation != generation
        };
        inner
            .test_run_observations
            .index()
            .runtime_tool(&bucket)
            .filter_map(|key| inner.test_run_observations.get(key))
            .any(matches_other)
            || inner
                .test_run_compacted
                .index()
                .runtime_tool(&bucket)
                .filter_map(|key| inner.test_run_compacted.get(key))
                .flat_map(|compacted| compacted.observations.iter())
                .any(matches_other)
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
