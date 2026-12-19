// Bounded, transient RUN-locator ingress for a previously observed
// launcher. Native thread/turn/item routing and the original check supply
// identity; output never starts/ends a check or supplies verification credit.
// All artifact/path validation stays in test_run/artifacts.rs.

use crate::api::run_blocking_api;
use crate::claude::EngramObservationProvenance;
use crate::codex::events::shared_codex_event_turn_id;
use crate::codex::reused_terminal::{
    BoundOrdinaryEarlierFallbackOutcome, codex_command_is_test_launcher,
    codex_guarded_provider_cwd_key,
};
use crate::codex::shared_codex_session_thread_id;
use crate::codex::terminal_ownership::{
    CODEX_DEFERRED_TERMINAL_BYTES, CODEX_DEFERRED_TERMINAL_LIMIT,
    apply_owned_shared_codex_notification, codex_turn_is_retired,
};
use crate::engram::check::{
    EngramCheckCommand, EngramCommandExit, engram_check_command_like,
    engram_launcher_observation_worktree, engram_network_path, engram_observed_focused_launch,
};
use crate::engram::declared_tests::engram_declared_start;
use crate::engram::host_adapter::sha256_hex;
use crate::engram::turn_checks::EngramHost;
use crate::engram::turn_checks::{
    CODEX_ORDINARY_COLLISION_CARD_OUTPUT, ENGRAM_TURN_CHECK_LIMIT, EngramTurnCheck,
    ReportedEndTargetFilter, engram_command_started_at, engram_command_write_places,
};
use crate::engram::unadmitted::runtime_observation_check_owner;
use crate::messages::{insert_message_on_record, message_index_on_record};
use crate::runtime::{CodexTurnState, SharedCodexSessionState, SharedCodexThreadMap};
use crate::session::{RuntimeToken, SessionRuntime};
use crate::state::{AppState, StateInner};
use crate::test_run::{
    CodexArtifactReplayOverride, TestRunNativeCompletionRefusal,
    classify_test_command_artifact_locator,
};
use crate::test_run::{
    LauncherOutputOwner, SelectedLauncherEvidence, TEST_RUN_REGISTRATION_DURABILITY_BUDGET,
    TestRunCausalBinding, TestRunCommandObservation, TestRunCommandOrigin, TestRunObservedArtifact,
    TestRunRegistration, current_typed_launch_turn, is_canonical_test_run_id,
    is_selected_check_command, is_selected_codex_full_command, is_selected_codex_launcher_command,
    parse_selected_launcher_command, recognized_selected_launcher_command,
    selected_codex_process_identity, stale_selected_launch, stale_typed_launch,
    test_run_command_execution_id, test_run_runtime_identity,
    typed_registration_matches_observation,
};
use crate::test_run::{TEST_RUN_PATH_MAX_BYTES, test_run_display_path, test_run_path_key};
use crate::turns::{infer_command_output_language, shell_language, stamp_now};
use crate::wire::{Agent, ApiError, Author, CommandStatus, Message, SessionStatus};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;

#[derive(Debug)]
struct ActiveCodexCommand {
    command: Option<String>,
    cwd: Option<String>,
    generation: Option<u64>,
    saw_selected: bool,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexRetiredCurrentMatch {
    None,
    ExactMirror,
    Contradictory,
}

#[derive(Clone, Debug)]
struct RetiredCodexCommand {
    command: Option<String>,
    cwd: Option<String>,
    generation: Option<u64>,
    selected: bool,
    declined: bool,
    settled_exit: Option<EngramCommandExit>,
    settled_execution_id: Option<String>,
    settled_locator_key: Option<String>,
}

const CODEX_RETIRED_CALL_LIMIT: usize = 256;
const CODEX_RETIRED_SELECTED_OVERFLOW_KEY_LIMIT: usize = 64;
const CODEX_CLOSED_QUEUE_LIMIT: usize = 4;
const CODEX_CLOSED_QUEUE_HANDOFF_FRAME_LIMIT: usize = 64;

struct RetainedClosedQueue {
    thread_id: String,
    request: String,
    runtime: RuntimeToken,
    generation: u64,
    queue: Weak<Mutex<CodexLaunchQueue>>,
}

struct RetainedClosedCommandCards {
    thread_id: String,
    runtime: RuntimeToken,
    generation: u64,
    cards: HashMap<String, String>,
}

#[derive(Default)]
pub(crate) struct RetainedClosedQueues {
    entries: Vec<RetainedClosedQueue>,
    overflow: usize,
    command_cards: std::collections::VecDeque<RetainedClosedCommandCards>,
    next_receive_seq: u64,
}

/// Per attachment and turn. The shell inherits its commandExecution id from
/// Codex. Only a confirmed provider start makes that id usable at startup.
#[derive(Default)]
pub(crate) struct CodexLaunchCalls {
    active: HashMap<String, ActiveCodexCommand>,
    retired: HashMap<String, RetiredCodexCommand>,
    retired_selected_overflow_generation: Option<u64>,
    retired_selected_overflow_keys_generation: Option<u64>,
    retired_selected_overflow_keys: HashSet<String>,
    retired_selected_overflow_keys_saturated: bool,
    #[cfg(test)]
    retired_limit_override: Option<usize>,
    #[cfg(test)]
    retired_selected_overflow_key_limit_override: Option<usize>,
    handled_earlier_locators: HashSet<(String, String)>,
    replaying_reply_locator: Option<CodexReplyLocator>,
    replaying_artifact_override: Option<CodexArtifactReplayOverride>,
    replaying_closed_ordinary_generation: Option<u64>,
    closed_queues: Vec<RetainedClosedQueue>,
    closed_queues_overflow: usize,
    next_receive_seq: u64,
    retained_closed_command_cards: std::collections::VecDeque<RetainedClosedCommandCards>,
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
    settled: bool,
    // This queue belongs to one request and thread. A provisional turn tag
    // is replay evidence, not the identity of a new launcher.
    streams: HashMap<Arc<str>, DeferredLaunchBudget>,
    // Preserve proof only for the original request after its ID-less close.
    pub(crate) closed_request: Option<String>,
    pub(crate) closed_runtime_generation: Option<(RuntimeToken, u64)>,
    pub(crate) closed_at: Option<std::time::Instant>,
    #[cfg(test)]
    pub(crate) closed_elapsed_override: Option<(String, std::time::Duration)>,
    pub(crate) closed_turn_duration_ms: Option<u64>,
    pub(crate) closed_command_cards: HashMap<String, String>,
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

    fn closed_replay_within_budget(&self, request: &str, closed_at: std::time::Instant) -> bool {
        self.closed_replay_within_budget_with_fallback(request, || closed_at.elapsed())
    }

    fn closed_replay_within_budget_with_fallback(
        &self,
        request: &str,
        fallback_elapsed: impl FnOnce() -> std::time::Duration,
    ) -> bool {
        #[cfg(test)]
        if let Some((ref target_request, elapsed)) = self.closed_elapsed_override
            && target_request == request
        {
            return elapsed < TEST_RUN_REGISTRATION_DURABILITY_BUDGET;
        }
        let _ = request;
        fallback_elapsed() < TEST_RUN_REGISTRATION_DURABILITY_BUDGET
    }
}

struct PendingLaunchFrame {
    receive_seq: u64,
    request: String,
    runtime_generation: Option<(RuntimeToken, u64)>,
    reused_ordinary_unresolved_tag: bool,
    handed_off_from_successor: bool,
    handoff_source_generation: Option<u64>,
    provisional_receipt_target: Option<(String, u64, std::sync::Weak<Mutex<CodexLaunchQueue>>)>,
    deferred_reply_locator: Option<CodexReplyLocator>,
    deferred_artifact_override: Option<CodexArtifactReplayOverride>,
    method: &'static str,
    frame: Value,
    dispatch_on_proof: bool,
    output_cut: bool,
    raw_output_exceeded_base_limit: bool,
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

    /// Reapplies the `> 256 KiB` mixed-key boundary when selected ownership on
    /// this item key appears between queueing and replay, matching the exact
    /// truncation and `Suppress` state produced when a launcher command is
    /// queued on a mixed key.
    fn enforce_mixed_key_base_limit(&mut self) {
        if !self.reused_ordinary_unresolved_tag || !self.raw_output_exceeded_base_limit {
            return;
        }
        self.deferred_reply_locator = None;
        self.deferred_artifact_override = Some(CodexArtifactReplayOverride::Suppress);
        self.output_cut = true;
        let item_ptr = if self.method == "codex/event/item_completed" {
            "/params/msg/item"
        } else {
            "/params/item"
        };
        if let Some(item) = self
            .frame
            .pointer_mut(item_ptr)
            .and_then(Value::as_object_mut)
            && item.contains_key("aggregatedOutput")
        {
            item.insert(
                "aggregatedOutput".to_owned(),
                json!(CODEX_TRUNCATED_OUTPUT_MARKER),
            );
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

#[cfg(test)]
#[test]
fn deferred_output_delta_coalescing_preserves_cross_queue_receive_order() {
    let mut seq = 0u64;
    let queue_c = Mutex::new(CodexLaunchQueue::default());
    let queue_b = Mutex::new(CodexLaunchQueue::default());
    let delta_method = "item/commandExecution/outputDelta";
    let make_delta = |text: &str| json!({"params":{"threadId":"thread","turnId":"turn-c","itemId":"item","delta":text}});
    let end_frame = json!({
        "params": {
            "threadId": "thread",
            "turnId": "turn-c",
            "item": {
                "type": "commandExecution",
                "id": "item",
                "command": "echo ok",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "ok\n",
            }
        }
    });

    // Adjacent fragments on the same queue coalesce into a single slot.
    defer_into_codex_launch_queue(
        &queue_c,
        &mut seq,
        "req-c",
        None,
        false,
        false,
        delta_method,
        &make_delta("part-1 "),
        true,
        true,
        None,
    );
    defer_into_codex_launch_queue(
        &queue_c,
        &mut seq,
        "req-c",
        None,
        false,
        false,
        delta_method,
        &make_delta("part-2\n"),
        true,
        true,
        None,
    );
    assert_eq!(queue_c.lock().unwrap().frames.len(), 1);
    assert_eq!(
        queue_c.lock().unwrap().frames[0]
            .frame
            .pointer("/params/delta")
            .and_then(Value::as_str),
        Some("part-1 part-2\n")
    );

    // Parking a frame into another queue advances the shared receive_seq so a
    // subsequent delta on C does not coalesce ahead of the parked completion.
    defer_into_codex_launch_queue(
        &queue_b,
        &mut seq,
        "req-b",
        None,
        true,
        true,
        "item/completed",
        &end_frame,
        true,
        false,
        None,
    );
    defer_into_codex_launch_queue(
        &queue_c,
        &mut seq,
        "req-c",
        None,
        false,
        false,
        delta_method,
        &make_delta("after-1 "),
        true,
        true,
        None,
    );
    // Adjacent fragments after the boundary still coalesce with each other.
    defer_into_codex_launch_queue(
        &queue_c,
        &mut seq,
        "req-c",
        None,
        false,
        false,
        delta_method,
        &make_delta("after-2\n"),
        true,
        true,
        None,
    );
    assert_eq!(queue_c.lock().unwrap().frames.len(), 2);

    // Merging the parked completion restores exact receive_seq order without renumbering.
    let parked = queue_b.lock().unwrap().frames.pop().unwrap();
    let parked_seq = parked.receive_seq;
    let mut c_locked = queue_c.lock().unwrap();
    insert_launch_frame_ordered(&mut c_locked.frames, parked);
    let methods_and_seqs: Vec<(&str, u64)> = c_locked
        .frames
        .iter()
        .map(|f| (f.method, f.receive_seq))
        .collect();
    assert_eq!(
        methods_and_seqs,
        vec![
            (delta_method, 1),
            ("item/completed", parked_seq),
            (delta_method, 3),
        ]
    );
    assert_eq!(parked_seq, 2);
    assert_eq!(
        c_locked.frames[2]
            .frame
            .pointer("/params/delta")
            .and_then(Value::as_str),
        Some("after-1 after-2\n")
    );
    drop(c_locked);

    // Same-thread/runtime turn rollover preserves `next_receive_seq` across
    // `take_retained_closed_queues` -> reset -> `restore_retained_closed_queues`
    // so new-turn deferrals stay strictly above retained pre-rollover frames
    // and never collide with pre-rollover delta coalescing guards.
    let runtime = RuntimeToken::Codex("rt-rollover".to_owned());
    let mut calls = CodexLaunchCalls::default();
    calls.defer("req-1", delta_method, &make_delta("b1\n"), true, true, None);
    {
        let mut locked = calls.pending.lock().unwrap();
        locked.closed_request = Some("req-1".to_owned());
        locked.closed_runtime_generation = Some((runtime.clone(), 1));
    }
    let retained_b_queue = Arc::clone(&calls.pending);
    let retained = calls.take_retained_closed_queues("thread", &runtime);
    let mut next_turn = CodexLaunchCalls::default();
    next_turn.restore_retained_closed_queues(retained);
    assert_eq!(next_turn.next_receive_seq, 1);
    next_turn.defer("req-2", delta_method, &make_delta("c1\n"), true, true, None);
    assert_eq!(next_turn.next_receive_seq, 2);
    // A late delta parked into retained B after C deferred a frame must NOT
    // coalesce into B's pre-rollover delta (seq 1 != next_receive_seq 2).
    defer_into_codex_launch_queue(
        &retained_b_queue,
        &mut next_turn.next_receive_seq,
        "req-1",
        Some((runtime.clone(), 1)),
        false,
        false,
        delta_method,
        &make_delta("b2\n"),
        true,
        true,
        None,
    );
    let b_seqs: Vec<u64> = retained_b_queue
        .lock()
        .unwrap()
        .frames
        .iter()
        .map(|f| f.receive_seq)
        .collect();
    assert_eq!(b_seqs, vec![1, 3]);
}

#[cfg(test)]
#[test]
fn closed_replay_within_budget_override_is_request_scoped_and_cleared_on_discard() {
    let queue = Mutex::new(CodexLaunchQueue::default());
    {
        let mut locked = queue.lock().unwrap();
        locked.closed_request = Some("req-c".to_owned());
        locked.closed_elapsed_override = Some(("req-c".to_owned(), std::time::Duration::ZERO));
        assert!(
            locked.closed_replay_within_budget_with_fallback("req-c", || {
                TEST_RUN_REGISTRATION_DURABILITY_BUDGET
            })
        );
        assert!(
            !locked.closed_replay_within_budget_with_fallback("req-other", || {
                TEST_RUN_REGISTRATION_DURABILITY_BUDGET
            })
        );
        assert!(
            locked.closed_replay_within_budget_with_fallback("req-other", || {
                std::time::Duration::ZERO
            })
        );
    }
    assert!(!discard_codex_launch_queue(&queue, "req-other"));
    assert!(queue.lock().unwrap().closed_elapsed_override.is_some());
    assert!(discard_codex_launch_queue(&queue, "req-c"));
    let locked = queue.lock().unwrap();
    assert!(locked.closed_elapsed_override.is_none());
    assert!(
        !locked.closed_replay_within_budget_with_fallback("req-c", || {
            TEST_RUN_REGISTRATION_DURABILITY_BUDGET
        })
    );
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
    pub(super) fn replaying_reply_locator(&self) -> Option<&CodexReplyLocator> {
        self.replaying_reply_locator.as_ref()
    }

    pub(crate) fn replaying_artifact_override(&self) -> Option<&CodexArtifactReplayOverride> {
        self.replaying_artifact_override.as_ref()
    }

    pub(super) fn replaying_closed_ordinary_generation(&self) -> Option<u64> {
        self.replaying_closed_ordinary_generation
    }

    #[cfg(test)]
    pub(crate) fn has_pending_request(&self, request: &str) -> bool {
        if self
            .pending
            .lock()
            .expect("Codex launch queue poisoned")
            .frames
            .iter()
            .any(|frame| frame.request == request)
        {
            return true;
        }
        self.closed_queues.iter().any(|entry| {
            entry.request == request
                && entry.queue.upgrade().is_some_and(|queue| {
                    queue
                        .lock()
                        .expect("Codex launch queue poisoned")
                        .frames
                        .iter()
                        .any(|frame| frame.request == request)
                })
        })
    }

    #[cfg(test)]
    pub(crate) fn has_closed_request(&self) -> bool {
        let pending = self.pending.lock().expect("Codex launch queue poisoned");
        if pending.closed_request.is_some() || pending.closed_runtime_generation.is_some() {
            return true;
        }
        drop(pending);
        self.closed_queues_overflow > 0
            || self.closed_queues.iter().any(|entry| {
                entry.queue.upgrade().is_some_and(|queue| {
                    let locked = queue.lock().expect("Codex launch queue poisoned");
                    locked.closed_request.as_deref() == Some(entry.request.as_str())
                        && locked.closed_runtime_generation.as_ref()
                            == Some(&(entry.runtime.clone(), entry.generation))
                })
            })
    }

    #[cfg(test)]
    pub(crate) fn closed_queue_for_request_for_test(
        &self,
        request: &str,
    ) -> Option<Arc<Mutex<CodexLaunchQueue>>> {
        self.closed_queues
            .iter()
            .find(|entry| entry.request == request)
            .and_then(|entry| entry.queue.upgrade())
    }

    #[cfg(test)]
    pub(crate) fn push_dummy_closed_frames_to_handoff_limit_for_test(&self, request: &str) -> bool {
        let Some(queue) = self.closed_queue_for_request_for_test(request) else {
            return false;
        };
        let mut locked = queue.lock().expect("Codex launch queue poisoned");
        let runtime_generation = locked.closed_runtime_generation.clone();
        let receive_seq = locked.frames.last().map_or(0, |f| f.receive_seq);
        while locked.frames.len() < CODEX_CLOSED_QUEUE_HANDOFF_FRAME_LIMIT {
            locked.frames.push(PendingLaunchFrame {
                receive_seq,
                request: request.to_owned(),
                runtime_generation: runtime_generation.clone(),
                reused_ordinary_unresolved_tag: false,
                handed_off_from_successor: false,
                handoff_source_generation: None,
                provisional_receipt_target: None,
                deferred_reply_locator: None,
                deferred_artifact_override: None,
                method: "item/commandExecution/outputDelta",
                frame: Value::Null,
                dispatch_on_proof: false,
                output_cut: false,
                raw_output_exceeded_base_limit: false,
                loss_route: None,
                loss_requires_unique: false,
                lost_terminal_command: None,
                original_start: None,
            });
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn retained_closed_queue_count(&self) -> (usize, usize) {
        (self.closed_queues.len(), self.closed_queues_overflow)
    }

    fn prune_closed_queues(&mut self) {
        self.closed_queues.retain(|entry| {
            entry.queue.upgrade().is_some_and(|queue| {
                let locked = queue.lock().expect("Codex launch queue poisoned");
                locked.closed_request.as_deref() == Some(entry.request.as_str())
                    && locked.closed_runtime_generation.as_ref()
                        == Some(&(entry.runtime.clone(), entry.generation))
            })
        });
    }

    /// Captures live closed-request handles for the same thread and runtime
    /// before `clear_shared_codex_turn_session_state` replaces `launch_calls`.
    pub(crate) fn take_retained_closed_queues(
        &mut self,
        thread_id: &str,
        runtime: &RuntimeToken,
    ) -> RetainedClosedQueues {
        self.prune_closed_queues();
        let mut entries: Vec<RetainedClosedQueue> = std::mem::take(&mut self.closed_queues)
            .into_iter()
            .filter(|entry| entry.thread_id == thread_id && entry.runtime == *runtime)
            .collect();
        let mut overflow = std::mem::take(&mut self.closed_queues_overflow);
        let pending_closed = {
            let locked = self.pending.lock().expect("Codex launch queue poisoned");
            match (
                locked.closed_request.as_ref().cloned(),
                locked.closed_runtime_generation.clone(),
            ) {
                (Some(req), Some((rt, turn_gen))) if rt == *runtime => Some((req, turn_gen)),
                _ => None,
            }
        };
        if let Some((request, generation)) = pending_closed
            && !entries.iter().any(|entry| entry.request == request)
        {
            if entries.len() < CODEX_CLOSED_QUEUE_LIMIT {
                entries.push(RetainedClosedQueue {
                    thread_id: thread_id.to_owned(),
                    request,
                    runtime: runtime.clone(),
                    generation,
                    queue: Arc::downgrade(&self.pending),
                });
            } else {
                overflow = overflow.saturating_add(1);
            }
        }
        let command_cards = std::mem::take(&mut self.retained_closed_command_cards)
            .into_iter()
            .filter(|entry| entry.thread_id == thread_id && entry.runtime == *runtime)
            .collect();
        RetainedClosedQueues {
            entries,
            overflow,
            command_cards,
            next_receive_seq: self.next_receive_seq,
        }
    }

    pub(crate) fn restore_retained_closed_queues(&mut self, retained: RetainedClosedQueues) {
        self.closed_queues = retained.entries;
        self.closed_queues_overflow = retained.overflow;
        self.retained_closed_command_cards = retained.command_cards;
        self.next_receive_seq = self.next_receive_seq.max(retained.next_receive_seq);
        self.prune_closed_queues();
    }

    pub(super) fn retain_closed_command_cards(
        &mut self,
        state: &AppState,
        session: &str,
        thread_id: &str,
        runtime: &RuntimeToken,
        generation: u64,
        mut cards: HashMap<String, String>,
    ) {
        cards.retain(|key, _| {
            state.codex_has_open_execution_for_key_generation(
                session, thread_id, runtime, key, generation,
            )
        });
        if cards.is_empty() {
            return;
        }
        self.retained_closed_command_cards.retain_mut(|entry| {
            if entry.thread_id != thread_id || entry.runtime != *runtime {
                return false;
            }
            entry.cards.retain(|key, _| {
                state.codex_has_open_execution_for_key_generation(
                    session,
                    &entry.thread_id,
                    &entry.runtime,
                    key,
                    entry.generation,
                )
            });
            !entry.cards.is_empty()
        });
        if let Some(existing) = self
            .retained_closed_command_cards
            .iter_mut()
            .find(|entry| entry.generation == generation)
        {
            for (key, card_id) in cards {
                if existing.cards.len() >= ENGRAM_TURN_CHECK_LIMIT
                    && !existing.cards.contains_key(&key)
                {
                    break;
                }
                existing.cards.insert(key, card_id);
            }
            return;
        }
        while self.retained_closed_command_cards.len() >= CODEX_CLOSED_QUEUE_LIMIT {
            self.retained_closed_command_cards.pop_front();
        }
        self.retained_closed_command_cards
            .push_back(RetainedClosedCommandCards {
                thread_id: thread_id.to_owned(),
                runtime: runtime.clone(),
                generation,
                cards,
            });
    }

    pub(super) fn peek_retained_closed_command_card(
        &self,
        thread_id: &str,
        runtime: &RuntimeToken,
        generation: u64,
        key: &str,
    ) -> Option<String> {
        self.retained_closed_command_cards
            .iter()
            .find(|entry| {
                entry.thread_id == thread_id
                    && entry.runtime == *runtime
                    && entry.generation == generation
            })
            .and_then(|entry| entry.cards.get(key).cloned())
    }

    pub(super) fn take_retained_closed_command_card(
        &mut self,
        thread_id: &str,
        runtime: &RuntimeToken,
        generation: u64,
        key: &str,
    ) -> Option<String> {
        let pos = self
            .retained_closed_command_cards
            .iter()
            .position(|entry| {
                entry.thread_id == thread_id
                    && entry.runtime == *runtime
                    && entry.generation == generation
            })?;
        let removed = self.retained_closed_command_cards[pos].cards.remove(key);
        if self.retained_closed_command_cards[pos].cards.is_empty() {
            self.retained_closed_command_cards.remove(pos);
        }
        removed
    }

    pub(crate) fn note_closed_request_settled(&mut self, request: &str, was_closed: bool) {
        let before = self.closed_queues.len();
        self.closed_queues.retain(|entry| entry.request != request);
        let removed = self.closed_queues.len() < before;
        self.prune_closed_queues();
        if was_closed && !removed {
            self.closed_queues_overflow = self.closed_queues_overflow.saturating_sub(1);
        }
    }

    /// Attempts to settle a unique earlier ordinary execution already pre-bound
    /// to an exact `RUN <dir>` directory before this frame. Shared by
    /// `replay_codex_launch_frames` and `finish_failed_request` so successful
    /// replays, closed replays, handed-off tag mismatches, and `turn/start`
    /// refusals/timeouts enforce the exact same bound-only ownership contract:
    /// same attachment/thread/runtime/key, excluding `source_generation`,
    /// `handoff_source_generation`, and `active_generation`, with zero
    /// `UnboundLocator` and zero binding from the frame itself.
    #[allow(clippy::too_many_arguments)]
    fn try_settle_bound_ordinary_earlier_frame(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        thread: &str,
        source_generation: Option<u64>,
        active_generation: Option<u64>,
        tag_id: &str,
        tag_known_earlier: bool,
        key: &str,
        candidate: &PendingLaunchFrame,
    ) -> bool {
        let Some(item) = candidate
            .frame
            .pointer("/params/item")
            .or_else(|| candidate.frame.pointer("/params/msg/item"))
        else {
            return false;
        };
        let Some(command) = item.get("command").and_then(Value::as_str) else {
            return false;
        };
        if is_selected_codex_launcher_command(command) {
            return false;
        }
        let exit = EngramHost::codex_command_exit(item);
        if exit == EngramCommandExit::NotFinished {
            return false;
        }
        if candidate.reused_ordinary_unresolved_tag
            && candidate.raw_output_exceeded_base_limit
            && (self.key_saw_selected_call(key, active_generation)
                || source_generation
                    .is_some_and(|source_gen| self.key_saw_selected_call(key, Some(source_gen)))
                || state.codex_item_key_involves_selected(session, runtime, key))
        {
            return false;
        }
        let reply_status = if let Some(status) = candidate.deferred_reply_locator.as_ref() {
            status.clone()
        } else if !candidate.output_cut && codex_command_is_test_launcher(Some(command)) {
            let allow_large_ordinary =
                !state.codex_item_key_involves_selected(session, runtime, key);
            codex_reply_locator_status_for(item, allow_large_ordinary)
        } else {
            CodexReplyLocator::Absent
        };
        let CodexReplyLocator::Parsed {
            path,
            saw_run,
            exceeded_base_limit,
        } = reply_status
        else {
            return false;
        };
        let target = match state.resolve_bound_ordinary_earlier_fallback_target(
            session,
            runtime,
            thread,
            source_generation,
            candidate.handoff_source_generation,
            active_generation,
            Some(tag_id),
            tag_known_earlier,
            key,
            item,
            &path,
            saw_run,
            exceeded_base_limit,
            self,
        ) {
            Some(BoundOrdinaryEarlierFallbackOutcome::ExactCollisionMarkerCleared {
                locator_key,
            }) => {
                self.record_handled_earlier_terminal(key, &locator_key);
                return true;
            }
            Some(BoundOrdinaryEarlierFallbackOutcome::Settle(target)) => target,
            None => return false,
        };
        let Some(exclude_gen) = active_generation.or(source_generation) else {
            return false;
        };
        if !state.session_matches_runtime_token(session, runtime)
            || Some(target.target_generation) == source_generation
            || Some(target.target_generation) == candidate.handoff_source_generation
            || Some(target.target_generation) == active_generation
        {
            return false;
        }
        let output = item
            .get("aggregatedOutput")
            .and_then(Value::as_str)
            .unwrap_or("");
        let outcome = if candidate.deferred_artifact_override.is_some() {
            state.note_engram_reported_end_with_artifact_override_excluding(
                session,
                key,
                command,
                output,
                exit,
                Some(exclude_gen),
                ReportedEndTargetFilter::ByLocator {
                    execution_id: Some(target.execution_id.as_str()),
                    carried_run_dir_key: target.carried_run_dir_key.as_deref(),
                    locator_key: &target.locator_key,
                    allow_unbound_observation: false,
                    allow_unbound_carried: target.carried_run_dir_key.is_none(),
                },
                false,
                candidate.deferred_artifact_override.as_ref(),
                #[cfg(test)]
                || {},
            )
        } else {
            state.engram_host().codex_reported_end_for_locator(
                session,
                key,
                command,
                output,
                exit,
                Some(exclude_gen),
                Some(target.execution_id.as_str()),
                target.carried_run_dir_key.as_deref(),
                &target.locator_key,
                false,
                target.carried_run_dir_key.is_none(),
                false,
            )
        };
        if outcome.consumed_terminal {
            self.record_handled_earlier_terminal(key, &target.locator_key);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_failed_request(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        thread_id: &str,
        queue: &Arc<Mutex<CodexLaunchQueue>>,
        request: &str,
        source_generation: Option<u64>,
        active_generation: Option<u64>,
        retired_turn_ids: &VecDeque<(String, String)>,
        terminal_identity_unresolved: bool,
        same_attachment: bool,
        same_thread: bool,
    ) {
        if same_attachment
            && same_thread
            && !terminal_identity_unresolved
            && state.session_matches_runtime_token(session, runtime)
        {
            self.prune_closed_queues();
            let rescued: Vec<PendingLaunchFrame> = {
                let mut locked = queue.lock().expect("Codex launch queue poisoned");
                let stale_closed = locked.closed_runtime_generation.as_ref().is_some_and(
                    |(closed_rt, closed_gen)| {
                        closed_rt != runtime || Some(*closed_gen) != source_generation
                    },
                );
                if stale_closed {
                    Vec::new()
                } else {
                    let mut kept = Vec::with_capacity(locked.frames.len());
                    let mut out = Vec::new();
                    for frame in locked.frames.drain(..) {
                        if frame.request == request
                            && frame.dispatch_on_proof
                            && frame.reused_ordinary_unresolved_tag
                            && frame.loss_route.is_none()
                            && !frame.loss_requires_unique
                            && frame.original_start.is_none()
                            && frame.method.ends_with("completed")
                        {
                            out.push(frame);
                        } else {
                            kept.push(frame);
                        }
                    }
                    locked.frames = kept;
                    out
                }
            };
            for mut frame in rescued {
                let Some(frame_thread) = shared_codex_session_thread_id(frame.method, &frame.frame)
                else {
                    continue;
                };
                if frame_thread != thread_id {
                    continue;
                }
                let Some((frame_rt, frame_gen)) = frame.runtime_generation.as_ref() else {
                    continue;
                };
                if frame_rt != runtime
                    || source_generation.is_some_and(|expected| *frame_gen != expected)
                {
                    continue;
                }
                let frame_source_gen = Some(*frame_gen);
                let Some(key) = launcher_frame_key(frame.method, &frame.frame).map(str::to_owned)
                else {
                    continue;
                };
                let tag_id = shared_codex_event_turn_id(&frame.frame).map(str::to_owned);
                let tag_known_earlier = tag_id.as_deref().is_some_and(|tid| {
                    retired_turn_ids.iter().any(|(retired_thread, retired_id)| {
                        retired_thread == thread_id && retired_id == tid
                    }) || state.codex_turn_id_known_earlier_generation(
                        session,
                        runtime,
                        tid,
                        frame_source_gen,
                    )
                });
                // Step 1: Settle a uniquely pre-bound earlier ordinary owner
                // before discarding or speculatively re-queueing (including
                // after a prior D->C handoff or under closed-queue overflow).
                if let Some(tid) = tag_id.as_deref()
                    && self.try_settle_bound_ordinary_earlier_frame(
                        state,
                        session,
                        runtime,
                        thread_id,
                        frame_source_gen,
                        active_generation,
                        tid,
                        tag_known_earlier,
                        &key,
                        &frame,
                    )
                {
                    continue;
                }
                // Step 1b: If this frame arrived while an exact provisional
                // successor request was open and was parked in this closed
                // queue, move the single frame back to that exact request (and
                // never any future turn) before discarding on failure.
                if !tag_known_earlier
                    && let Some((target_req, target_gen, target_weak)) =
                        frame.provisional_receipt_target.take()
                {
                    match handoff_provisional_receipt_frame(
                        state,
                        session,
                        runtime,
                        thread_id,
                        Arc::as_ptr(queue),
                        frame_source_gen,
                        None,
                        active_generation,
                        &self.pending,
                        &self.closed_queues,
                        &target_req,
                        target_gen,
                        &target_weak,
                        frame,
                    ) {
                        Ok(()) => continue,
                        Err(returned) => frame = returned,
                    }
                }
                // Step 2: Preserve the one-handoff cap and overflow fence for
                // speculative handoff to a unique open earlier closed queue.
                if frame.handed_off_from_successor
                    || tag_known_earlier
                    || self.closed_queues_overflow != 0
                {
                    continue;
                }
                let mut matching: Vec<(String, RuntimeToken, u64, Arc<Mutex<CodexLaunchQueue>>)> =
                    Vec::new();
                for entry in &self.closed_queues {
                    if entry.thread_id != thread_id
                        || entry.runtime != *runtime
                        || entry.request == request
                    {
                        continue;
                    }
                    if state.codex_has_open_execution_for_key_generation(
                        session,
                        thread_id,
                        runtime,
                        &key,
                        entry.generation,
                    ) && let Some(queue_arc) = entry.queue.upgrade()
                        && !Arc::ptr_eq(&queue_arc, queue)
                    {
                        matching.push((
                            entry.request.clone(),
                            entry.runtime.clone(),
                            entry.generation,
                            queue_arc,
                        ));
                    }
                }
                if matching.len() == 1 {
                    let (req_b, rt_b, gen_b, queue_b) = matching.pop().unwrap();
                    let mut locked_b = queue_b.lock().expect("Codex launch queue poisoned");
                    if state.session_matches_runtime_token(session, runtime)
                        && locked_b.closed_request.as_deref() == Some(req_b.as_str())
                        && locked_b.closed_runtime_generation.as_ref()
                            == Some(&(rt_b.clone(), gen_b))
                        && locked_b.frames.len() < CODEX_CLOSED_QUEUE_HANDOFF_FRAME_LIMIT
                    {
                        let orig_source_gen = frame.handoff_source_generation.or(frame_source_gen);
                        frame.request = req_b;
                        frame.runtime_generation = Some((rt_b, gen_b));
                        frame.handed_off_from_successor = true;
                        frame.handoff_source_generation = orig_source_gen;
                        insert_launch_frame_ordered(&mut locked_b.frames, frame);
                    }
                }
            }
        }
        let was_closed = discard_codex_launch_queue(queue, request);
        queue.lock().expect("Codex launch queue poisoned").settled = true;
        if same_attachment {
            let is_current_pending = Arc::ptr_eq(queue, &self.pending);
            if !is_current_pending {
                let _ = discard_codex_launch_queue(&self.pending, request);
            }
            self.note_closed_request_settled(request, was_closed && !is_current_pending);
            self.changed.notify_waiters();
        }
    }

    pub(crate) fn defer(
        &mut self,
        request: &str,
        method: &str,
        frame: &Value,
        dispatch_on_proof: bool,
        admitted_item: bool,
        original_start: Option<Box<DeferredFocusedStart>>,
    ) {
        defer_into_codex_launch_queue(
            &self.pending,
            &mut self.next_receive_seq,
            request,
            None,
            false,
            false,
            method,
            frame,
            dispatch_on_proof,
            admitted_item,
            original_start,
        );
    }
}

pub(crate) fn discard_codex_launch_queue(queue: &Mutex<CodexLaunchQueue>, request: &str) -> bool {
    let mut pending = queue.lock().expect("Codex launch queue poisoned");
    pending.frames.retain(|frame| frame.request != request);
    if pending.closed_request.as_deref() == Some(request) {
        pending.closed_request = None;
        pending.closed_runtime_generation = None;
        pending.closed_at = None;
        #[cfg(test)]
        {
            pending.closed_elapsed_override = None;
        }
        pending.closed_turn_duration_ms = None;
        pending.closed_command_cards.clear();
        true
    } else {
        false
    }
}

fn codex_refusal_retained_bytes(refusal: &TestRunNativeCompletionRefusal) -> usize {
    // Conservative stack + BTreeMap heap allocation upper bound (std BTreeMap
    // B=6 holds up to 11 entries per leaf node; include node header, allocator
    // rounding, and per-entry overhead so retained refusal cost is never
    // under-counted).
    let heap_bytes = if refusal.observed.is_empty() {
        0
    } else {
        let leaf_nodes = refusal.observed.len().div_ceil(11);
        let internal_nodes = leaf_nodes.saturating_sub(1);
        leaf_nodes
            .saturating_add(internal_nodes)
            .saturating_mul(64)
            .saturating_add(refusal.observed.len().saturating_mul(8))
    };
    size_of_val(refusal).saturating_add(heap_bytes)
}

fn codex_associate_retained_bytes(directory: &FsPath, run_id: &str) -> usize {
    size_of::<PathBuf>()
        .saturating_add(directory.as_os_str().len())
        .saturating_add(size_of::<String>())
        .saturating_add(run_id.len())
}

fn codex_deferred_evidence_bytes(
    reply_locator: Option<&CodexReplyLocator>,
    artifact_override: Option<&CodexArtifactReplayOverride>,
) -> usize {
    let locator_bytes = match reply_locator {
        Some(CodexReplyLocator::Parsed { path, .. }) => {
            size_of::<PathBuf>().saturating_add(path.as_os_str().len())
        }
        Some(
            CodexReplyLocator::Contradictory
            | CodexReplyLocator::Absent
            | CodexReplyLocator::OverflowedIndentedLocator,
        )
        | None => 0,
    };
    let override_bytes = match artifact_override {
        Some(CodexArtifactReplayOverride::Associate { directory, run_id }) => {
            codex_associate_retained_bytes(directory, run_id)
        }
        Some(CodexArtifactReplayOverride::Refuse(refusal)) => codex_refusal_retained_bytes(refusal),
        Some(CodexArtifactReplayOverride::Suppress) | None => 0,
    };
    locator_bytes.saturating_add(override_bytes)
}

fn insert_launch_frame_ordered(frames: &mut Vec<PendingLaunchFrame>, frame: PendingLaunchFrame) {
    let index = frames.partition_point(|existing| existing.receive_seq <= frame.receive_seq);
    frames.insert(index, frame);
}

#[allow(clippy::too_many_arguments)]
fn defer_into_codex_launch_queue(
    queue: &Mutex<CodexLaunchQueue>,
    next_receive_seq: &mut u64,
    request: &str,
    runtime_generation: Option<(RuntimeToken, u64)>,
    reused_ordinary_unresolved_tag: bool,
    allow_large_ordinary: bool,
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
    let mut pending = queue.lock().expect("Codex launch queue poisoned");
    let bytes = match measure_json_encoded_bytes_capped(frame, CODEX_DEFERRED_TERMINAL_BYTES) {
        EncodedJsonSize::Exact(len) => len,
        EncodedJsonSize::ExceedsLimit => CODEX_DEFERRED_TERMINAL_BYTES + 1,
        EncodedJsonSize::SerializeError => return,
    };
    let mut output_cut = false;
    let mut raw_output_exceeded_base_limit = false;
    let mut deferred_reply_locator = None;
    let mut deferred_artifact_override = None;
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
        let mut fell_back_to_loss_overflow = false;
        if reserved {
            // Keep the real start and terminal even if all transient output
            // slots have been consumed. The locator reader itself refuses
            // snapshots above this size unless confirmed pure ordinary.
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
                let is_launcher_command =
                    codex_command_is_test_launcher(item.get("command").and_then(Value::as_str));
                let mut raw_output_cut = false;
                if let Some(body) = item["aggregatedOutput"].as_str() {
                    raw_output_cut = body.len() > CODEX_LOCATOR_CHUNK_LIMIT;
                    raw_output_exceeded_base_limit = raw_output_cut;
                    output_cut = raw_output_cut;
                    if reused_ordinary_unresolved_tag
                        && (allow_large_ordinary || !raw_output_cut)
                        && is_launcher_command
                    {
                        // Preserve bounded locator-validation evidence from the
                        // full original aggregate before compacting validator
                        // lines so encoded >64 KiB ordinary launcher outputs
                        // (including <=256 KiB bodies and JSON-escaped frames)
                        // produce identical dispositions on either side of
                        // start confirmation, while keeping the 256 KiB parser
                        // limit independent for mixed/selected keys.
                        let locator_status =
                            codex_reply_locator_status_for(item, allow_large_ordinary);
                        deferred_artifact_override =
                            Some(match classify_test_command_artifact_locator(body) {
                                Ok(Some((directory, run_id))) => {
                                    CodexArtifactReplayOverride::Associate { directory, run_id }
                                }
                                Ok(None) => CodexArtifactReplayOverride::Suppress,
                                Err(refusal) => CodexArtifactReplayOverride::Refuse(refusal),
                            });
                        control["aggregatedOutput"] = match &locator_status {
                            CodexReplyLocator::Parsed { path, .. } => {
                                json!(compact_deferred_launcher_output(body, Some(path.as_path())))
                            }
                            CodexReplyLocator::Contradictory
                            | CodexReplyLocator::Absent
                            | CodexReplyLocator::OverflowedIndentedLocator => {
                                json!(compact_deferred_launcher_output(body, None))
                            }
                        };
                        deferred_reply_locator = Some(locator_status);
                    } else {
                        if reused_ordinary_unresolved_tag && is_launcher_command && raw_output_cut {
                            deferred_artifact_override =
                                Some(CodexArtifactReplayOverride::Suppress);
                        }
                        control["aggregatedOutput"] = if raw_output_cut {
                            json!(CODEX_TRUNCATED_OUTPUT_MARKER)
                        } else {
                            json!(body)
                        };
                    }
                }
                if method == "codex/event/item_completed" {
                    compact["params"]["msg"] = json!({"item":control});
                } else {
                    compact["params"]["item"] = control;
                }
                // Apply the strict 64 KiB combined evidence budget only to
                // `reused_ordinary_unresolved_tag` launcher compaction;
                // non-launcher direct checks and non-reused deferred terminals
                // keep the base <=256 KiB body / >256 KiB `output_cut`
                // contract unchanged.
                if reused_ordinary_unresolved_tag && is_launcher_command {
                    let fits_with_evidence = matches!(
                        measure_json_encoded_bytes_capped(&compact, CODEX_DEFERRED_TERMINAL_BYTES),
                        EncodedJsonSize::Exact(compact_bytes)
                            if compact_bytes.saturating_add(codex_deferred_evidence_bytes(
                                deferred_reply_locator.as_ref(),
                                deferred_artifact_override.as_ref(),
                            )) <= CODEX_DEFERRED_TERMINAL_BYTES
                    );
                    if !fits_with_evidence {
                        if !matches!(
                            deferred_reply_locator,
                            Some(
                                CodexReplyLocator::Contradictory
                                    | CodexReplyLocator::OverflowedIndentedLocator
                            )
                        ) {
                            deferred_reply_locator = None;
                        }
                        output_cut = true;
                        if let Some(compact_item) =
                            compact.pointer_mut(item_ptr).and_then(Value::as_object_mut)
                        {
                            compact_item.insert(
                                "aggregatedOutput".to_owned(),
                                json!(CODEX_TRUNCATED_OUTPUT_MARKER),
                            );
                        }
                        let marker_size = measure_json_encoded_bytes_capped(
                            &compact,
                            CODEX_DEFERRED_TERMINAL_BYTES,
                        );
                        let strip_optional_output = |compact: &mut Value| -> EncodedJsonSize {
                            if let Some(compact_item) =
                                compact.pointer_mut(item_ptr).and_then(Value::as_object_mut)
                            {
                                compact_item.remove("aggregatedOutput");
                            }
                            measure_json_encoded_bytes_capped(
                                compact,
                                CODEX_DEFERRED_TERMINAL_BYTES,
                            )
                        };
                        match deferred_artifact_override.take() {
                            Some(CodexArtifactReplayOverride::Refuse(refusal)) => {
                                let refusal_bytes = codex_refusal_retained_bytes(&refusal);
                                if matches!(
                                    marker_size,
                                    EncodedJsonSize::Exact(marker_bytes)
                                        if marker_bytes.saturating_add(refusal_bytes)
                                            <= CODEX_DEFERRED_TERMINAL_BYTES
                                ) {
                                    deferred_artifact_override =
                                        Some(CodexArtifactReplayOverride::Refuse(refusal));
                                } else {
                                    // Reserve space for `Refuse` before the
                                    // optional marker text; if even the minimal
                                    // frame + `Refuse` exceeds 64 KiB, settle
                                    // safely via `Suppress` (if the minimal
                                    // frame fits) or the bounded loss-overflow
                                    // route without silent drop or credit.
                                    match strip_optional_output(&mut compact) {
                                        EncodedJsonSize::Exact(omitted_bytes)
                                            if omitted_bytes.saturating_add(refusal_bytes)
                                                <= CODEX_DEFERRED_TERMINAL_BYTES =>
                                        {
                                            deferred_artifact_override =
                                                Some(CodexArtifactReplayOverride::Refuse(refusal));
                                        }
                                        EncodedJsonSize::Exact(_) => {
                                            deferred_artifact_override =
                                                Some(CodexArtifactReplayOverride::Suppress);
                                        }
                                        _ => {
                                            deferred_reply_locator = None;
                                            deferred_artifact_override = None;
                                            fell_back_to_loss_overflow = true;
                                        }
                                    }
                                }
                            }
                            Some(CodexArtifactReplayOverride::Associate { directory, run_id }) => {
                                let associate_bytes =
                                    codex_associate_retained_bytes(&directory, &run_id);
                                if let EncodedJsonSize::Exact(marker_bytes) = marker_size {
                                    if (!raw_output_cut || allow_large_ordinary)
                                        && marker_bytes.saturating_add(associate_bytes)
                                            <= CODEX_DEFERRED_TERMINAL_BYTES
                                    {
                                        deferred_artifact_override =
                                            Some(CodexArtifactReplayOverride::Associate {
                                                directory,
                                                run_id,
                                            });
                                    } else {
                                        deferred_artifact_override =
                                            Some(CodexArtifactReplayOverride::Suppress);
                                    }
                                } else if matches!(
                                    strip_optional_output(&mut compact),
                                    EncodedJsonSize::Exact(_)
                                ) {
                                    deferred_artifact_override =
                                        Some(CodexArtifactReplayOverride::Suppress);
                                } else {
                                    deferred_reply_locator = None;
                                    deferred_artifact_override = None;
                                    fell_back_to_loss_overflow = true;
                                }
                            }
                            Some(CodexArtifactReplayOverride::Suppress) | None => {
                                if matches!(marker_size, EncodedJsonSize::Exact(_))
                                    || matches!(
                                        strip_optional_output(&mut compact),
                                        EncodedJsonSize::Exact(_)
                                    )
                                {
                                    deferred_artifact_override =
                                        Some(CodexArtifactReplayOverride::Suppress);
                                } else {
                                    deferred_reply_locator = None;
                                    deferred_artifact_override = None;
                                    fell_back_to_loss_overflow = true;
                                }
                            }
                        }
                    }
                }
                if !fell_back_to_loss_overflow {
                    saved = Some(compact);
                }
            }
        }
        if !reserved || fell_back_to_loss_overflow {
            // Deltas are chunks of a byte stream, not separate lines. A
            // packet split into many tiny pieces costs one replay slot,
            // provided no cross-queue frame was received since `last`.
            if !fell_back_to_loss_overflow
                && method == "item/commandExecution/outputDelta"
                && let Some(delta) = frame.pointer("/params/delta").and_then(Value::as_str)
                && delta.len() <= CODEX_DEFERRED_TERMINAL_BYTES - budget.bytes
                && let Some(last) = pending.frames.last_mut()
                && last.receive_seq == *next_receive_seq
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
            if full || fell_back_to_loss_overflow {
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
    *next_receive_seq = next_receive_seq
        .checked_add(1)
        .expect("Codex launch receive_seq overflow");
    let receive_seq = *next_receive_seq;
    pending.frames.push(PendingLaunchFrame {
        receive_seq,
        request: request.to_owned(),
        runtime_generation,
        reused_ordinary_unresolved_tag,
        handed_off_from_successor: false,
        handoff_source_generation: None,
        provisional_receipt_target: None,
        deferred_reply_locator,
        deferred_artifact_override,
        method,
        frame: saved.unwrap_or_else(|| frame.clone()),
        dispatch_on_proof,
        output_cut,
        raw_output_exceeded_base_limit,
        loss_route,
        loss_requires_unique,
        lost_terminal_command,
        original_start,
    });
}

impl CodexLaunchCalls {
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

    fn retired_selected_overflow_key_limit(&self) -> usize {
        #[cfg(test)]
        if let Some(limit) = self.retired_selected_overflow_key_limit_override {
            return limit;
        }
        CODEX_RETIRED_SELECTED_OVERFLOW_KEY_LIMIT
    }

    #[cfg(test)]
    pub(crate) fn set_retired_selected_overflow_key_limit_for_test(&mut self, limit: usize) {
        self.retired_selected_overflow_key_limit_override = Some(limit);
    }

    #[cfg(test)]
    pub(crate) fn retired_selected_overflow_state_for_test(
        &self,
        generation: u64,
    ) -> (bool, usize, bool) {
        let stale_veto = self.retired_selected_overflow_generation == Some(generation);
        if self.retired_selected_overflow_keys_generation == Some(generation) {
            (
                stale_veto,
                self.retired_selected_overflow_keys.len(),
                self.retired_selected_overflow_keys_saturated,
            )
        } else {
            (stale_veto, 0, false)
        }
    }

    fn record_retired_selected_overflow(&mut self, turn_gen: u64, key: &str) {
        self.retired_selected_overflow_generation = Some(turn_gen);
        if self.retired_selected_overflow_keys_generation != Some(turn_gen) {
            self.retired_selected_overflow_keys_generation = Some(turn_gen);
            self.retired_selected_overflow_keys.clear();
            self.retired_selected_overflow_keys_saturated = false;
        }
        if self.retired_selected_overflow_keys.contains(key) {
            return;
        }
        if self.retired_selected_overflow_keys.len() < self.retired_selected_overflow_key_limit() {
            self.retired_selected_overflow_keys.insert(key.to_owned());
        } else {
            self.retired_selected_overflow_keys_saturated = true;
        }
    }

    fn retired_generation_command(&self, key: &str, generation: u64) -> Option<&str> {
        let retired = self.retired.get(key)?;
        (retired.generation == Some(generation))
            .then(|| retired.command.as_deref())
            .flatten()
    }

    fn normalize_command_and_cwd(item: &Value) -> (Option<String>, Option<String>) {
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
        (command, cwd)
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
        let (command, cwd) = Self::normalize_command_and_cwd(item);
        let command_is_selected = command
            .as_deref()
            .is_some_and(is_selected_codex_launcher_command);
        if let Some(prior) = self.active.get_mut(key) {
            if command_is_selected {
                prior.saw_selected = true;
            }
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
        } else if let Some(turn_gen) = generation
            && (self
                .retired
                .get(key)
                .is_some_and(|retired| retired.generation == Some(turn_gen))
                || (self.retired_selected_overflow_generation == Some(turn_gen)
                    && command
                        .as_deref()
                        .is_none_or(is_selected_codex_launcher_command)))
        {
            if command_is_selected && self.retired_selected_overflow_generation == Some(turn_gen) {
                self.record_retired_selected_overflow(turn_gen, key);
            }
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
                    saw_selected: command_is_selected,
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
        #[cfg(windows)]
        {
            test_run_path_key(active) != test_run_path_key(completed)
        }
        #[cfg(not(windows))]
        {
            match (
                codex_guarded_provider_cwd_key(Some(active)),
                codex_guarded_provider_cwd_key(Some(completed)),
            ) {
                (Some(a), Some(c)) => a != c,
                _ => FsPath::new(active) != FsPath::new(completed),
            }
        }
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
            false,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn retire_active_terminal_item_with_settlement(
        &mut self,
        key: &str,
        generation: Option<u64>,
        item: &Value,
        settled_execution_id: Option<String>,
        settled_locator_key: Option<String>,
        provisional: bool,
        declined_abandoned: bool,
        settled_exit: Option<EngramCommandExit>,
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
            let selected = removed.saw_selected
                || removed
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
                        declined: declined_abandoned,
                        settled_exit,
                        settled_execution_id,
                        settled_locator_key,
                    },
                );
            } else {
                if selected && let Some(turn_gen) = removed.generation {
                    self.record_retired_selected_overflow(turn_gen, key);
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

    /// Records terminal retirement for an accepted completion-only command on a
    /// confirmed active generation without synthesizing a start. Preserves
    /// `retired_limit()`, overflow bookkeeping, and any existing active or
    /// same-generation retired proof.
    pub(crate) fn retire_completion_only_terminal_item(
        &mut self,
        key: &str,
        generation: Option<u64>,
        item: &Value,
    ) {
        let Some(turn_gen) = generation else {
            return;
        };
        if key.is_empty()
            || key.len() > 256
            || EngramHost::codex_command_exit(item) == EngramCommandExit::NotFinished
            || self.active.contains_key(key)
            || self
                .retired
                .get(key)
                .is_some_and(|entry| entry.generation == Some(turn_gen))
        {
            return;
        }
        let (command, cwd) = Self::normalize_command_and_cwd(item);
        let selected = command
            .as_deref()
            .is_some_and(is_selected_codex_launcher_command);
        let limit = self.retired_limit();
        if self.retired.len() < limit || self.retired.contains_key(key) {
            self.retired.insert(
                key.to_owned(),
                RetiredCodexCommand {
                    command,
                    cwd,
                    generation: Some(turn_gen),
                    selected,
                    declined: false,
                    settled_exit: None,
                    settled_execution_id: None,
                    settled_locator_key: None,
                },
            );
        } else if selected {
            self.record_retired_selected_overflow(turn_gen, key);
        }
        self.changed.notify_waiters();
    }

    pub(crate) fn key_saw_selected_call(&self, key: &str, generation: Option<u64>) -> bool {
        if let Some(entry) = self.active.get(key)
            && (generation.is_none() || entry.generation == generation)
            && entry.saw_selected
        {
            return true;
        }
        if let Some(entry) = self.retired.get(key)
            && (generation.is_none() || entry.generation == generation)
            && entry.selected
        {
            return true;
        }
        if let Some(gen_id) = generation
            && self.retired_selected_overflow_keys_generation == Some(gen_id)
        {
            return self.retired_selected_overflow_keys.contains(key)
                || self.retired_selected_overflow_keys_saturated;
        }
        false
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

    pub(crate) fn retired_matches_current_settled(
        &self,
        key: &str,
        generation: Option<u64>,
        command: &str,
        item: &Value,
        item_declined: bool,
        execution_id: Option<&str>,
    ) -> CodexRetiredCurrentMatch {
        let Some(entry) = self.retired.get(key) else {
            return CodexRetiredCurrentMatch::None;
        };
        if entry.generation != generation
            || entry.selected
            || entry.command.as_deref() != Some(command)
            || Self::item_cwd_mismatches(entry.cwd.as_deref(), item)
            || entry.settled_execution_id.as_deref() != execution_id
        {
            return CodexRetiredCurrentMatch::None;
        }
        let item_exit = EngramHost::codex_command_exit(item);
        let exact_match = if item_declined {
            entry.declined
                && entry.settled_locator_key.is_none()
                && entry.settled_exit == Some(item_exit)
        } else {
            !entry.declined && entry.settled_exit == Some(item_exit)
        };
        if exact_match {
            CodexRetiredCurrentMatch::ExactMirror
        } else {
            CodexRetiredCurrentMatch::Contradictory
        }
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

    /// Runs `defer_into_codex_launch_queue` on an ordinary reused-item
    /// completion frame, installs its `deferred_reply_locator` into
    /// `replaying_reply_locator`, and returns the compacted frame so replay
    /// parity tests exercise the real compaction path.
    #[cfg(test)]
    pub(crate) fn compact_deferred_ordinary_terminal_and_arm_reply_locator_for_test(
        &mut self,
        request: &str,
        runtime: RuntimeToken,
        generation: u64,
        frame: &Value,
    ) -> Value {
        let queue = Mutex::new(CodexLaunchQueue::default());
        let mut seq = 0;
        defer_into_codex_launch_queue(
            &queue,
            &mut seq,
            request,
            Some((runtime, generation)),
            true,
            true,
            "item/completed",
            frame,
            true,
            false,
            None,
        );
        let mut pending = queue.into_inner().expect("test launch queue poisoned");
        let queued = pending
            .frames
            .pop()
            .expect("deferred ordinary terminal must be queued");
        self.replaying_reply_locator = queued.deferred_reply_locator;
        queued.frame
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
        let (Some(key), Some(thread)) = (
            launcher_frame_key(method, frame),
            shared_codex_session_thread_id(method, frame),
        ) else {
            return DeferUnprovenLauncherFrame::NotDeferred;
        };
        if Some(thread) != self.thread_id.as_deref() {
            return DeferUnprovenLauncherFrame::NotDeferred;
        }
        self.launch_calls.prune_closed_queues();
        let provisional_turn =
            (self.turn_started_before_response || self.turn_id_provisional) && self.turn_started;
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
        let is_finished_command_completed = method.ends_with("completed")
            && frame_item.is_some_and(|item| {
                item.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("commandExecution"))
                    && EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished
            });
        let tag_matches_confirmed_active_turn = self.turn_started
            && !self.turn_id_provisional
            && !self.turn_started_before_response
            && self.turn_id.as_deref().is_some()
            && tag == self.turn_id.as_deref();
        let ordinary_closed_candidate_eligible = is_finished_command_completed
            && tag.is_some()
            && !tag_matches_confirmed_active_turn
            && !is_finished_selected_full
            && !frame_command.is_some_and(is_selected_codex_launcher_command);
        if ordinary_closed_candidate_eligible {
            let mut closed_candidates: Vec<(String, u64, Arc<Mutex<CodexLaunchQueue>>)> =
                Vec::new();
            if !provisional_turn {
                let pending_closed = {
                    let locked = self
                        .launch_calls
                        .pending
                        .lock()
                        .expect("Codex launch queue poisoned");
                    match (
                        locked.closed_request.as_ref(),
                        locked.closed_runtime_generation.as_ref(),
                    ) {
                        (Some(req), Some((rt, turn_gen))) if rt == runtime => {
                            Some((req.clone(), *turn_gen))
                        }
                        _ => None,
                    }
                };
                if let Some((req, turn_gen)) = pending_closed {
                    closed_candidates.push((req, turn_gen, Arc::clone(&self.launch_calls.pending)));
                }
            }
            for entry in &self.launch_calls.closed_queues {
                if entry.thread_id != thread || entry.runtime != *runtime {
                    continue;
                }
                if closed_candidates
                    .iter()
                    .any(|(req, _, _)| req == &entry.request)
                {
                    continue;
                }
                if let Some(queue_arc) = entry.queue.upgrade() {
                    closed_candidates.push((entry.request.clone(), entry.generation, queue_arc));
                }
            }
            closed_candidates.retain(|(_, turn_gen, _)| {
                let tag_known_earlier = tag.is_some_and(|id| {
                    codex_turn_is_retired(self, id)
                        || state.codex_turn_id_known_earlier_generation(
                            session,
                            runtime,
                            id,
                            Some(*turn_gen),
                        )
                });
                !tag_known_earlier
                    && state.codex_has_open_execution_for_key_generation(
                        session, thread, runtime, key, *turn_gen,
                    )
                    && state
                        .codex_item_key_reused_across_generations(session, runtime, key, *turn_gen)
            });
            let overflow = self.launch_calls.closed_queues_overflow > 0;
            if !provisional_turn {
                if !overflow && closed_candidates.len() == 1 {
                    let (req, turn_gen, queue_arc) = closed_candidates.pop().unwrap();
                    let allow_large_ordinary =
                        !state.codex_item_key_involves_selected(session, runtime, key);
                    defer_into_codex_launch_queue(
                        &queue_arc,
                        &mut self.launch_calls.next_receive_seq,
                        &req,
                        Some((runtime.clone(), turn_gen)),
                        true,
                        allow_large_ordinary,
                        method,
                        frame,
                        true,
                        false,
                        None,
                    );
                    return DeferUnprovenLauncherFrame::Deferred;
                }
                if overflow || closed_candidates.len() > 1 {
                    return DeferUnprovenLauncherFrame::NotDeferred;
                }
            } else {
                let current_key_reused = self.active_turn_generation.is_some_and(|gen_c| {
                    state.codex_item_key_reused_across_generations(session, runtime, key, gen_c)
                });
                if current_key_reused && !closed_candidates.is_empty() {
                    let c_has_open = self.active_turn_generation.is_some_and(|gen_c| {
                        state.codex_has_open_execution_for_key_generation(
                            session, thread, runtime, key, gen_c,
                        ) || self
                            .launch_calls
                            .active_generation_command(key, gen_c)
                            .is_some()
                            || self.recorder.command_messages.contains_key(key)
                    });
                    if !c_has_open && !overflow && closed_candidates.len() == 1 {
                        let (req, turn_gen, queue_arc) = closed_candidates.pop().unwrap();
                        let allow_large_ordinary =
                            !state.codex_item_key_involves_selected(session, runtime, key);
                        let provisional_target = self
                            .pending_turn_start_request_id
                            .as_ref()
                            .zip(self.active_turn_generation)
                            .map(|(pending_req, pending_gen)| {
                                (
                                    pending_req.clone(),
                                    pending_gen,
                                    Arc::downgrade(&self.launch_calls.pending),
                                )
                            });
                        let before_len = queue_arc
                            .lock()
                            .expect("Codex launch queue poisoned")
                            .frames
                            .len();
                        defer_into_codex_launch_queue(
                            &queue_arc,
                            &mut self.launch_calls.next_receive_seq,
                            &req,
                            Some((runtime.clone(), turn_gen)),
                            true,
                            allow_large_ordinary,
                            method,
                            frame,
                            true,
                            false,
                            None,
                        );
                        if let Some(target) = provisional_target {
                            let mut locked = queue_arc.lock().expect("Codex launch queue poisoned");
                            if locked.frames.len() > before_len
                                && let Some(pushed) = locked.frames.last_mut()
                                && pushed.request == req
                                && pushed.reused_ordinary_unresolved_tag
                            {
                                pushed.provisional_receipt_target = Some(target);
                            }
                        }
                        return DeferUnprovenLauncherFrame::Deferred;
                    }
                    // Ambiguity (`c_has_open`, multiple closed candidates, or
                    // overflow) does not prove contradiction: fall through so
                    // one copy parks in the provisional successor's pending
                    // queue without adopting `tag`.
                }
            }
        }
        let queue = self
            .launch_calls
            .pending
            .lock()
            .expect("Codex launch queue poisoned");
        let closed_ordinary_binding = (!provisional_turn)
            .then(|| {
                let closed_req = queue.closed_request.as_deref()?;
                let (closed_rt, closed_gen) = queue.closed_runtime_generation.as_ref()?;
                (closed_rt == runtime).then_some((closed_req, *closed_gen))
            })
            .flatten();
        let (request, generation) = if provisional_turn {
            let (Some(request), Some(generation)) = (
                self.pending_turn_start_request_id.as_deref(),
                self.active_turn_generation,
            ) else {
                return DeferUnprovenLauncherFrame::NotDeferred;
            };
            (request, generation)
        } else if let Some((closed_req, closed_gen)) = closed_ordinary_binding {
            (closed_req, closed_gen)
        } else {
            if queue
                .closed_runtime_generation
                .as_ref()
                .is_some_and(|(closed_rt, _)| closed_rt != runtime)
            {
                return DeferUnprovenLauncherFrame::NotDeferred;
            }
            let (Some(request), Some(generation)) =
                (queue.closed_request.as_deref(), self.active_turn_generation)
            else {
                return DeferUnprovenLauncherFrame::NotDeferred;
            };
            (request, generation)
        };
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
        let tag_known_earlier = tag.is_some_and(|id| {
            codex_turn_is_retired(self, id)
                || state.codex_turn_id_known_earlier_generation(
                    session,
                    runtime,
                    id,
                    Some(generation),
                )
        });
        let reused_ordinary_unresolved_tag = provisional_turn
            && is_finished_command_completed
            && tag.is_some()
            && !tag_known_earlier
            && !tag_matches_confirmed_active_turn
            && !is_finished_selected_full
            && active_selected_cmd.is_none()
            && !frame_command.is_some_and(is_selected_codex_launcher_command)
            && state.codex_item_key_reused_across_generations(session, runtime, key, generation);
        let hold = if method == "item/started" {
            launch.is_some() || selected_start
        } else {
            (tag.is_some() && admitted_item)
                || admitted_selected
                || active_selected_contradiction
                || active_ordinary_contradicts_selected_full
                || retired_contradicts_selected_full
                || reused_ordinary_unresolved_tag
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
            if method.ends_with("completed") && !reused_ordinary_unresolved_tag {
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
            let allow_large_ordinary = reused_ordinary_unresolved_tag
                && !state.codex_item_key_involves_selected(session, runtime, key);
            defer_into_codex_launch_queue(
                &self.launch_calls.pending,
                &mut self.launch_calls.next_receive_seq,
                &request,
                Some((runtime.clone(), generation)),
                reused_ordinary_unresolved_tag,
                allow_large_ordinary,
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

/// Outcome of attempting to settle a contradictory closed ordinary execution.
///
/// - `Settled`: the closed ordinary execution was settled to `Unknown` (and its
///   historical card finished as `Error`) with no `PASS` credit.
/// - `MixedKeyFallback`: a selected run joined the reused item key before
///   settlement; closed-queue replay falls through once to
///   `apply_owned_shared_codex_notification`, whereas the race-only live
///   `settle_contradictory_closed_ordinary_execution` wrapper drops the frame
///   with no mutation.
/// - `NotApplicable`: no matching open closed ordinary execution was eligible
///   for contradictory settlement.
enum ContradictoryClosedOrdinaryOutcome {
    Settled,
    MixedKeyFallback,
    NotApplicable,
}

/// Settles a closed early-terminated ordinary execution to `Unknown` (and
/// finishes its historical command card as `Error`) once independent native
/// `turn/start` confirmation proves the contradictory terminal belongs to
/// `turn_generation`. Never grants `PASS` credit and never disturbs an active
/// successor turn.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_contradictory_closed_ordinary_execution(
    state: &AppState,
    session: &str,
    runtime: &RuntimeToken,
    thread: &str,
    turn_generation: u64,
    active_turn_started: bool,
    active_generation: Option<u64>,
    key: &str,
    command: &str,
    item: &Value,
    card_id: Option<&str>,
) -> bool {
    matches!(
        settle_contradictory_closed_ordinary_execution_outcome(
            state,
            session,
            runtime,
            thread,
            turn_generation,
            active_turn_started,
            active_generation,
            key,
            command,
            item,
            card_id,
        ),
        ContradictoryClosedOrdinaryOutcome::Settled
    )
}

#[allow(clippy::too_many_arguments)]
fn settle_contradictory_closed_ordinary_execution_outcome(
    state: &AppState,
    session: &str,
    runtime: &RuntimeToken,
    thread: &str,
    turn_generation: u64,
    active_turn_started: bool,
    active_generation: Option<u64>,
    key: &str,
    command: &str,
    item: &Value,
    card_id: Option<&str>,
) -> ContradictoryClosedOrdinaryOutcome {
    if is_selected_codex_launcher_command(command) {
        return ContradictoryClosedOrdinaryOutcome::MixedKeyFallback;
    }
    if active_turn_started && active_generation == Some(turn_generation) {
        return ContradictoryClosedOrdinaryOutcome::NotApplicable;
    }
    let item_cwd_key = codex_guarded_provider_cwd_key(item.get("cwd").and_then(Value::as_str));
    let pending_outputs = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let Some(index) = inner.find_session_index(session) else {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        };
        let record = &inner.sessions[index];
        if !record.runtime.matches_runtime_token(runtime)
            || record
                .external_session_id
                .as_deref()
                .is_some_and(|ext| ext != thread)
        {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        }
        // Recheck key-wide selected ownership under the exact same StateInner
        // lock before any mutation: if a selected launch now shares `key`,
        // return unhandled so replay falls through once to the shared mixed-key
        // route with zero state change.
        if AppState::codex_item_key_involves_selected_locked(&inner, index, session, runtime, key) {
            return ContradictoryClosedOrdinaryOutcome::MixedKeyFallback;
        }
        let provenance = EngramObservationProvenance::Runtime {
            token: runtime.clone(),
            turn_generation,
        };
        let exec_id = test_run_command_execution_id(record, &provenance, key);
        if record.engram.has_consumed_codex_terminal(&exec_id)
            || record
                .engram
                .is_collision_retained_codex_execution(&exec_id)
        {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        }
        let Some(row) = inner.test_run_observations.get(&exec_id) else {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        };
        let runtime_identity = test_run_runtime_identity(record, &provenance);
        let tool = sha256_hex(key.as_bytes());
        if row.summary.owner_session_id.as_deref() != Some(session)
            || row.runtime_identity != runtime_identity
            || row.tool_identity != tool
            || row.turn_generation != turn_generation
            || row.selected_launch
            || !EngramHost::reported_command_matches_observation(command, row)
        {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        }
        if let (Some(item_cwd), Some(recorded_cwd)) = (
            item_cwd_key.as_deref(),
            record.engram.codex_execution_cwd(runtime, &exec_id),
        ) && recorded_cwd != item_cwd
        {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        }
        if inner
            .test_run_registrations
            .index()
            .causal_execution(&exec_id)
            .filter_map(|id| inner.test_run_registrations.get(id))
            .any(|reg| {
                reg.initiating_session_id == session
                    && matches!(
                        reg.causal_binding.as_ref(),
                        Some(TestRunCausalBinding::SelectedLaunch { execution_id, .. })
                            if execution_id == &exec_id
                    )
            })
        {
            return ContradictoryClosedOrdinaryOutcome::MixedKeyFallback;
        }
        let mut carried_identities = Vec::new();
        for carried in &record.engram.carried_checks {
            if !carried.ends_by_report || carried.check.key != key || carried.check.end.is_some() {
                continue;
            }
            if carried.execution_id.as_deref() == Some(exec_id.as_str()) {
                if is_selected_check_command(&carried.check.command)
                    || !EngramHost::reported_command_matches_carried(command, carried)
                {
                    return ContradictoryClosedOrdinaryOutcome::NotApplicable;
                }
                carried_identities
                    .push((carried.check.host_turn_ref.clone(), carried.check.sequence));
            }
        }
        // Shared provider-end predicate: an artifact scan may have already set
        // `row.summary.ended_at` before the provider terminal arrived. Still
        // reconcile while `exec_id` awaits provider end in `carried_checks`,
        // `pending_launcher_outputs`, or `running_codex_tests` (preserving the
        // existing artifact verdict via `settle_ambiguous_ordinary_codex_collision_locked`).
        if !AppState::codex_execution_awaits_provider_end_locked(
            &inner, index, runtime, key, &exec_id,
        ) {
            return ContradictoryClosedOrdinaryOutcome::NotApplicable;
        }
        // Independent confirmation of C's native turn ID proves this exact
        // execution ended even if another same-key turn also closed; release
        // only `exec_id`'s running marker while preserving all other markers.
        state.settle_ambiguous_ordinary_codex_collision_locked(
            &mut inner,
            index,
            session,
            runtime,
            key,
            command,
            &[exec_id],
            &carried_identities,
            None,
            false,
        )
    };
    state.finish_launcher_outputs(session, pending_outputs);
    if let Some(card) = card_id
        && let Err(error) = state.finish_historical_command_message(
            session,
            card,
            CODEX_ORDINARY_COLLISION_CARD_OUTPUT,
            CommandStatus::Error,
        )
    {
        eprintln!("runtime state warning> closed contradictory Codex command card: {error:#}");
    }
    ContradictoryClosedOrdinaryOutcome::Settled
}

#[allow(clippy::too_many_arguments)]
fn handoff_provisional_receipt_frame(
    state: &AppState,
    session: &str,
    runtime: &RuntimeToken,
    thread: &str,
    source_queue: *const Mutex<CodexLaunchQueue>,
    source_generation: Option<u64>,
    pending_turn_start_request_id: Option<&str>,
    active_generation: Option<u64>,
    pending_queue: &Arc<Mutex<CodexLaunchQueue>>,
    closed_queues: &[RetainedClosedQueue],
    target_req: &str,
    target_gen: u64,
    target_weak: &std::sync::Weak<Mutex<CodexLaunchQueue>>,
    mut candidate: PendingLaunchFrame,
) -> Result<(), PendingLaunchFrame> {
    if shared_codex_session_thread_id(candidate.method, &candidate.frame) != Some(thread) {
        return Err(candidate);
    }
    let Some(target_arc) = target_weak.upgrade() else {
        return Err(candidate);
    };
    if std::ptr::eq(Arc::as_ptr(&target_arc), source_queue) {
        return Err(candidate);
    }
    let is_current_pending = Arc::ptr_eq(&target_arc, pending_queue);
    let is_retained_closed = !is_current_pending
        && closed_queues.iter().any(|entry| {
            entry.request == target_req
                && entry.generation == target_gen
                && entry.thread_id == thread
                && entry.runtime == *runtime
                && entry
                    .queue
                    .upgrade()
                    .is_some_and(|q| Arc::ptr_eq(&q, &target_arc))
        });
    if !is_current_pending && !is_retained_closed {
        return Err(candidate);
    }
    let mut locked = target_arc.lock().expect("Codex launch queue poisoned");
    let session_and_thread_match = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session)
            .and_then(|index| inner.sessions.get(index))
            .is_some_and(|record| {
                record.runtime.matches_runtime_token(runtime)
                    && record
                        .external_session_id
                        .as_deref()
                        .is_none_or(|ext| ext == thread)
            })
    };
    if !session_and_thread_match
        || locked.settled
        || locked.frames.len() >= CODEX_CLOSED_QUEUE_HANDOFF_FRAME_LIMIT
    {
        return Err(candidate);
    }
    let matches_closed_target = locked.closed_request.as_deref() == Some(target_req)
        && locked.closed_runtime_generation.as_ref() == Some(&(runtime.clone(), target_gen));
    if is_current_pending {
        let matches_open_pending = locked.closed_request.is_none()
            && active_generation == Some(target_gen)
            && pending_turn_start_request_id.is_none_or(|req| req == target_req);
        if !matches_open_pending && !matches_closed_target {
            return Err(candidate);
        }
    } else if !matches_closed_target {
        return Err(candidate);
    }
    let orig_source_gen = candidate
        .handoff_source_generation
        .or(source_generation)
        .or_else(|| candidate.runtime_generation.as_ref().map(|(_, g)| *g));
    candidate.request = target_req.to_owned();
    candidate.runtime_generation = Some((runtime.clone(), target_gen));
    candidate.handed_off_from_successor = true;
    candidate.handoff_source_generation = orig_source_gen;
    candidate.provisional_receipt_target = None;
    insert_launch_frame_ordered(&mut locked.frames, candidate);
    Ok(())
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
    let mut pending = {
        let mut locked = queue.lock().expect("Codex launch queue poisoned");
        let taken = std::mem::take(&mut *locked);
        locked.settled = true;
        taken
    };
    let was_closed_request = pending.closed_request.as_deref() == Some(request);
    let is_current_pending = std::ptr::eq(queue, Arc::as_ptr(&shared.launch_calls.pending));
    if closed {
        shared
            .launch_calls
            .note_closed_request_settled(request, was_closed_request && !is_current_pending);
    }
    if shared.terminal_identity_unresolved {
        return;
    }
    if closed
        && pending
            .closed_runtime_generation
            .as_ref()
            .is_some_and(|(rt, turn_gen)| rt != runtime || Some(*turn_gen) != generation)
    {
        return;
    }
    if let (Some(native_id), Some(thread), Some(turn_gen)) =
        (native, shared.thread_id.as_deref(), generation)
    {
        let mut extract_matching =
            |other_queue: &Mutex<CodexLaunchQueue>, require_provisional_target: bool| {
                let mut other = other_queue.lock().expect("Codex launch queue poisoned");
                let mut kept = Vec::with_capacity(other.frames.len());
                for mut frame in other.frames.drain(..) {
                    let target_matches = !require_provisional_target
                        || frame.provisional_receipt_target.as_ref().is_some_and(
                            |(req, target_gen, _)| req == request && *target_gen == turn_gen,
                        );
                    let matches_reply = target_matches
                        && frame.dispatch_on_proof
                        && frame.reused_ordinary_unresolved_tag
                        && frame.loss_route.is_none()
                        && !frame.loss_requires_unique
                        && frame.original_start.is_none()
                        && frame.method.ends_with("completed")
                        && frame
                            .runtime_generation
                            .as_ref()
                            .is_some_and(|(rt, _)| rt == runtime)
                        && shared_codex_session_thread_id(frame.method, &frame.frame)
                            == Some(thread)
                        && shared_codex_event_turn_id(&frame.frame) == Some(native_id);
                    if matches_reply {
                        frame.request = request.to_owned();
                        frame.runtime_generation = Some((runtime.clone(), turn_gen));
                        frame.provisional_receipt_target = None;
                        insert_launch_frame_ordered(&mut pending.frames, frame);
                    } else {
                        kept.push(frame);
                    }
                }
                other.frames = kept;
            };
        if closed && !is_current_pending {
            extract_matching(&shared.launch_calls.pending, false);
        }
        for entry in &shared.launch_calls.closed_queues {
            if entry.thread_id != thread || entry.runtime != *runtime || entry.request == request {
                continue;
            }
            if let Some(other_queue) = entry.queue.upgrade()
                && !std::ptr::eq(Arc::as_ptr(&other_queue), queue)
                && !Arc::ptr_eq(&other_queue, &shared.launch_calls.pending)
            {
                extract_matching(&other_queue, !closed);
            }
        }
    }
    // Pre-scan the bounded replay batch once for qualifying selected
    // `item/started` frames confirmed by this reply so FIFO dispatch order
    // stays unchanged while earlier `> 256 KiB` ordinary terminals on the same
    // key still enforce the mixed-key output limit ahead of fallback/dispatch.
    let queued_selected_keys: HashSet<String> = if let Some(native_id) = native
        && let Some(thread) = shared.thread_id.as_deref()
    {
        pending
            .frames
            .iter()
            .filter_map(|candidate| {
                if !candidate.dispatch_on_proof
                    || candidate.loss_route.is_some()
                    || candidate.request != request
                    || candidate.method != "item/started"
                    || candidate
                        .runtime_generation
                        .as_ref()
                        .is_some_and(|(rt, turn_gen)| {
                            rt != runtime || Some(*turn_gen) != generation
                        })
                    || shared_codex_session_thread_id(candidate.method, &candidate.frame)
                        != Some(thread)
                    || shared_codex_event_turn_id(&candidate.frame) != Some(native_id)
                {
                    return None;
                }
                let is_selected = candidate
                    .frame
                    .pointer("/params/item/command")
                    .and_then(Value::as_str)
                    .is_some_and(is_selected_codex_launcher_command);
                if !is_selected {
                    return None;
                }
                launcher_frame_key(candidate.method, &candidate.frame).map(str::to_owned)
            })
            .collect()
    } else {
        HashSet::new()
    };
    let mut lost_ends = HashMap::new();
    let frames = std::mem::take(&mut pending.frames);
    for mut candidate in frames {
        if candidate.request != request {
            continue;
        }
        if candidate
            .runtime_generation
            .as_ref()
            .is_some_and(|(rt, turn_gen)| rt != runtime || Some(*turn_gen) != generation)
        {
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
        if candidate.reused_ordinary_unresolved_tag
            && candidate.raw_output_exceeded_base_limit
            && !loss_marker
            && let Some(key) = launcher_frame_key(candidate.method, &candidate.frame)
        {
            let command_is_selected = candidate
                .frame
                .pointer("/params/item/command")
                .or_else(|| candidate.frame.pointer("/params/msg/item/command"))
                .and_then(Value::as_str)
                .is_some_and(is_selected_codex_launcher_command);
            let key_involves_selected =
                command_is_selected
                    || queued_selected_keys.contains(key)
                    || shared
                        .launch_calls
                        .key_saw_selected_call(key, shared.active_turn_generation)
                    || generation.is_some_and(|gen_id| {
                        shared.launch_calls.key_saw_selected_call(key, Some(gen_id))
                    })
                    || shared.turn_state.launcher_output.iter().any(
                        |((_, _, item_key), output)| item_key == key && output.is_launch_only(),
                    )
                    || state.codex_item_key_involves_selected(session, runtime, key);
            if key_involves_selected {
                candidate.enforce_mixed_key_base_limit();
            }
        }
        let frame_command_str = candidate
            .frame
            .pointer("/params/item/command")
            .or_else(|| candidate.frame.pointer("/params/msg/item/command"))
            .and_then(Value::as_str);
        let deferred_earlier_completed = !closed
            && candidate.dispatch_on_proof
            && !loss_marker
            && candidate.original_start.is_none()
            && candidate.method.ends_with("completed")
            && tag.is_some()
            && tag.as_deref() != native
            && (frame_command_str.is_some_and(is_selected_codex_full_command)
                || (candidate.reused_ordinary_unresolved_tag
                    && !frame_command_str.is_some_and(is_selected_codex_launcher_command)));
        let ordinary_earlier_tagged_candidate = candidate.reused_ordinary_unresolved_tag
            && candidate.dispatch_on_proof
            && !loss_marker
            && !candidate.loss_requires_unique
            && candidate.original_start.is_none()
            && candidate.method.ends_with("completed")
            && tag.is_some()
            && tag.as_deref() != native
            && !frame_command_str.is_some_and(is_selected_codex_launcher_command);
        if ordinary_earlier_tagged_candidate
            && let Some(tag_id) = tag.as_deref()
            && let Some(thread) = shared.thread_id.as_deref()
            && let Some(key) =
                launcher_frame_key(candidate.method, &candidate.frame).map(str::to_owned)
        {
            let tag_known_earlier = codex_turn_is_retired(shared, tag_id)
                || state
                    .codex_turn_id_known_earlier_generation(session, runtime, tag_id, generation);
            if !tag_known_earlier || closed {
                // Step 1: Check for a unique, already pre-bound earlier ordinary
                // owner FIRST (before any speculative `D -> C` closed-queue
                // handoff, and also when a previously handed-off frame fails
                // tag confirmation on C's replay). Contradictory `RUN` locators
                // cannot pick an owner here, but still remain eligible for the
                // single speculative Step 2 handoff so independent tag proof on
                // C can settle C as `Unknown` with an `Error` card.
                if shared.launch_calls.try_settle_bound_ordinary_earlier_frame(
                    state,
                    session,
                    runtime,
                    thread,
                    generation,
                    shared.active_turn_generation,
                    tag_id,
                    tag_known_earlier,
                    &key,
                    &candidate,
                ) {
                    continue;
                }
                // Step 1b: If this mismatched closed-queue frame arrived while
                // an exact provisional successor request was open, move the
                // single frame to that exact request (never any future turn)
                // so the successor's matching reply still receives it once.
                if closed
                    && !tag_known_earlier
                    && let Some((target_req, target_gen, target_weak)) =
                        candidate.provisional_receipt_target.take()
                {
                    match handoff_provisional_receipt_frame(
                        state,
                        session,
                        runtime,
                        thread,
                        queue,
                        generation,
                        shared.pending_turn_start_request_id.as_deref(),
                        shared.active_turn_generation,
                        &shared.launch_calls.pending,
                        &shared.launch_calls.closed_queues,
                        &target_req,
                        target_gen,
                        &target_weak,
                        candidate,
                    ) {
                        Ok(()) => continue,
                        Err(returned) => candidate = returned,
                    }
                }
                // Step 2: No exact pre-bound earlier owner resolved. If this
                // frame has not already been speculatively handed off and
                // `tag_id` is still unknown, attempt one speculative handoff
                // into the unique open earlier closed queue on this key.
                // `handed_off_from_successor` prevents re-queueing loops.
                if !tag_known_earlier && !candidate.handed_off_from_successor {
                    shared.launch_calls.prune_closed_queues();
                    if shared.launch_calls.closed_queues_overflow == 0 {
                        let mut matching: Vec<(String, u64, Arc<Mutex<CodexLaunchQueue>>)> =
                            Vec::new();
                        for entry in &shared.launch_calls.closed_queues {
                            if entry.thread_id != thread
                                || entry.runtime != *runtime
                                || entry.request == request
                            {
                                continue;
                            }
                            if state.codex_has_open_execution_for_key_generation(
                                session,
                                thread,
                                runtime,
                                &key,
                                entry.generation,
                            ) && let Some(queue_arc) = entry.queue.upgrade()
                                && !std::ptr::eq(Arc::as_ptr(&queue_arc), queue)
                            {
                                matching.push((entry.request.clone(), entry.generation, queue_arc));
                            }
                        }
                        if matching.len() == 1 {
                            let (req_b, gen_b, queue_b) = matching.pop().unwrap();
                            let mut locked_b = queue_b.lock().expect("Codex launch queue poisoned");
                            if state.session_matches_runtime_token(session, runtime)
                                && locked_b.closed_request.as_deref() == Some(req_b.as_str())
                                && locked_b.closed_runtime_generation.as_ref()
                                    == Some(&(runtime.clone(), gen_b))
                                && locked_b.frames.len() < CODEX_CLOSED_QUEUE_HANDOFF_FRAME_LIMIT
                            {
                                let orig_source_gen =
                                    candidate.handoff_source_generation.or(generation);
                                candidate.request = req_b;
                                candidate.runtime_generation = Some((runtime.clone(), gen_b));
                                candidate.handed_off_from_successor = true;
                                candidate.handoff_source_generation = orig_source_gen;
                                insert_launch_frame_ordered(&mut locked_b.frames, candidate);
                                drop(locked_b);
                                continue;
                            }
                        }
                    }
                }
                continue;
            }
        }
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
            ) && pending.closed_replay_within_budget(request, closed_at)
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
            } else if closed
                && candidate.reused_ordinary_unresolved_tag
                && !loss_marker
                && !candidate.loss_requires_unique
                && candidate.method.ends_with("completed")
                && tag.is_some()
                && tag.as_deref() == native
                && let Some(item) = candidate
                    .frame
                    .pointer("/params/item")
                    .or_else(|| candidate.frame.pointer("/params/msg/item"))
                && EngramHost::codex_command_exit(item) != EngramCommandExit::NotFinished
            {
                let key_involves_selected = shared
                    .launch_calls
                    .current_call_state(key, shared.active_turn_generation)
                    .1
                    || state.codex_item_key_involves_selected(session, runtime, key);
                let reply_is_contradictory = match candidate.deferred_reply_locator.as_ref() {
                    Some(status) => matches!(status, CodexReplyLocator::Contradictory),
                    None => {
                        !candidate.output_cut
                            && codex_command_is_test_launcher(frame_command_str)
                            && matches!(
                                codex_reply_locator_status_for(item, !key_involves_selected),
                                CodexReplyLocator::Contradictory
                            )
                    }
                };
                if reply_is_contradictory && !key_involves_selected {
                    let mut route_to_shared_mixed_key = false;
                    if let (Some(turn_gen), Some(command)) = (generation, frame_command_str) {
                        let card_id =
                            pending.closed_command_cards.get(key).cloned().or_else(|| {
                                shared.launch_calls.peek_retained_closed_command_card(
                                    thread, runtime, turn_gen, key,
                                )
                            });
                        match settle_contradictory_closed_ordinary_execution_outcome(
                            state,
                            session,
                            runtime,
                            thread,
                            turn_gen,
                            shared.turn_started,
                            shared.active_turn_generation,
                            key,
                            command,
                            item,
                            card_id.as_deref(),
                        ) {
                            ContradictoryClosedOrdinaryOutcome::Settled => {
                                pending.closed_command_cards.remove(key);
                                shared.launch_calls.take_retained_closed_command_card(
                                    thread, runtime, turn_gen, key,
                                );
                            }
                            ContradictoryClosedOrdinaryOutcome::MixedKeyFallback => {
                                route_to_shared_mixed_key = true;
                            }
                            ContradictoryClosedOrdinaryOutcome::NotApplicable => {}
                        }
                    }
                    if !route_to_shared_mixed_key {
                        continue;
                    }
                }
                // This exact ordinary reused-item completion was deferred for
                // this request/runtime/generation and now matches the proven
                // native turn ID after an ID-less early close. Let it fall
                // through to `apply_owned_shared_codex_notification`, where
                // `resolve_codex_earlier_locator_target` fences settlement to
                // `generation` via the turn ID recorded by `start_turn.rs`.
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
            let item = candidate
                .frame
                .pointer("/params/item")
                .or_else(|| candidate.frame.pointer("/params/msg/item"));
            let preserve_measured_capture = !loss_marker
                && candidate.reused_ordinary_unresolved_tag
                && candidate.lost_terminal_command.is_none()
                && matches!(
                    candidate.method,
                    "item/completed" | "codex/event/item_completed"
                )
                && matches!(
                    candidate.deferred_reply_locator,
                    Some(CodexReplyLocator::Parsed { .. })
                )
                && matches!(
                    candidate.deferred_artifact_override,
                    Some(
                        CodexArtifactReplayOverride::Associate { .. }
                            | CodexArtifactReplayOverride::Refuse(_)
                    )
                )
                && capture.as_deref().is_some_and(|output| {
                    output.matches_measured_ordinary_terminal(generation, item)
                });
            if !preserve_measured_capture {
                if let Some(output) = capture {
                    if !loss_marker && output.is_launch_only() {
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
        }
        if deferred_earlier_completed
            && candidate.output_cut
            && !(candidate.reused_ordinary_unresolved_tag
                && candidate.deferred_reply_locator.is_some())
        {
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
        let previous_locator = std::mem::replace(
            &mut shared.launch_calls.replaying_reply_locator,
            candidate.deferred_reply_locator.take(),
        );
        let previous_artifact_override = std::mem::replace(
            &mut shared.launch_calls.replaying_artifact_override,
            candidate.deferred_artifact_override.take(),
        );
        let previous_closed_ordinary_gen = std::mem::replace(
            &mut shared.launch_calls.replaying_closed_ordinary_generation,
            (closed && candidate.reused_ordinary_unresolved_tag)
                .then_some(generation)
                .flatten(),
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
        shared.launch_calls.replaying_closed_ordinary_generation = previous_closed_ordinary_gen;
        shared.launch_calls.replaying_artifact_override = previous_artifact_override;
        shared.launch_calls.replaying_reply_locator = previous_locator;
        shared.recorder.reported_start_runtime = previous_reported_runtime;
        shared.recorder.reported_start_provenance = previous_reported_provenance;
        shared.recorder.native_tool_provenance = previous;
        if let Err(error) = result {
            eprintln!("runtime state warning> deferred Codex launcher: {error:#}");
        }
    }
    if closed
        && !pending.closed_command_cards.is_empty()
        && let (Some(thread), Some(turn_gen)) = (shared.thread_id.as_deref(), generation)
    {
        shared.launch_calls.retain_closed_command_cards(
            state,
            session,
            thread,
            runtime,
            turn_gen,
            pending.closed_command_cards,
        );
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
    generation: u64,
    capture: CodexLauncherLocator,
    // Set only when a non-empty turnless delta matched this active capture
    // but was rejected by the attribution guard: disqualifies `CleanEmpty`
    // for the `declined` shortcut without invalidating normal stream parsing.
    declined_clean_empty_lost: bool,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexStreamLocatorStatus {
    /// Confirmed launcher stream capture observed neither locator/RUN evidence
    /// nor invalidation/contradiction.
    CleanEmpty,
    /// Launcher stream observed no locator/RUN evidence or contradiction, but a
    /// rejected unattributed turnless delta disqualified `CleanEmpty` certainty
    /// for the `declined` shortcut without making normal completions contradictory.
    UnprovenEmpty,
    /// Unambiguous canonical locator observed in the stream.
    Observed(PathBuf),
    /// Stream capture was invalidated, observed conflicting/non-canonical/
    /// trailing locator evidence, or saw RUN/provisional evidence.
    Contradictory,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CodexLauncherLocator {
    line: String,
    skipping_line: bool,
    saw_run: bool,
    overflow_indented_locator: bool,
    trimmed_prefix: [u8; 9],
    trimmed_prefix_len: u8,
    pub(crate) locator: Option<PathBuf>,
    pub(crate) invalid: bool,
}

impl CodexLauncherOutput {
    pub(crate) fn invalidate(&mut self) {
        self.provisional_run = None;
        self.capture.invalid = true;
    }

    pub(crate) fn note_unattributed_turnless_delta(&mut self) {
        self.declined_clean_empty_lost = true;
    }

    pub(crate) fn matches_generation(&self, generation: Option<u64>) -> bool {
        Some(self.generation) == generation
    }

    fn offer_pending_run(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        key: &str,
    ) {
        if self.capture.has_contradictory_locator() {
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

    fn matches_measured_ordinary_terminal(
        &self,
        generation: Option<u64>,
        item: Option<&Value>,
    ) -> bool {
        let CodexLauncherStart::Measured(check) = &self.start else {
            return false;
        };
        if !self.matches_generation(generation) {
            return false;
        }
        item.and_then(|i| i.get("command").and_then(Value::as_str))
            .is_some_and(|cmd| {
                !is_selected_codex_launcher_command(cmd)
                    && engram_check_command_like(cmd, &check.command).as_ref()
                        == Some(&check.command)
            })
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

    pub(crate) fn observed_stream_status(&self) -> CodexStreamLocatorStatus {
        let mut stream = self.capture.clone();
        if stream.has_complete_run_directory() {
            stream.append("\n", false);
        }
        if stream.has_contradictory_locator() {
            return CodexStreamLocatorStatus::Contradictory;
        }
        if let Some(path) = stream.locator {
            return if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_canonical_test_run_id)
            {
                CodexStreamLocatorStatus::Observed(path)
            } else {
                CodexStreamLocatorStatus::Contradictory
            };
        }
        let trailing_line = stream.line.trim_start();
        let has_trailing_locator_prefix = !stream.skipping_line
            && (CodexLauncherLocator::line_locator(trailing_line.trim_end(), false).is_some()
                || trailing_line.starts_with("RUN ")
                || trailing_line.starts_with("STARTED ")
                || trailing_line.starts_with("results: "));
        if stream.saw_run
            || stream.overflow_indented_locator
            || self.provisional_run.is_some()
            || has_trailing_locator_prefix
        {
            CodexStreamLocatorStatus::Contradictory
        } else if self.declined_clean_empty_lost {
            CodexStreamLocatorStatus::UnprovenEmpty
        } else {
            CodexStreamLocatorStatus::CleanEmpty
        }
    }

    /// A provider can tag a delayed terminal with the successor turn. When
    /// both starts named the same command and item, the end needs a locator
    /// independently observed in this invocation's stream.
    pub(super) fn reply_matches_launch(
        &self,
        item: &Value,
        reply_locator_override: Option<&CodexReplyLocator>,
        artifact_override: Option<&CodexArtifactReplayOverride>,
    ) -> bool {
        if !self.reused_command() {
            return true;
        }
        let mut stream = self.capture.clone();
        if stream.has_complete_run_directory() {
            stream.append("\n", false);
        }
        if stream.has_contradictory_locator() {
            return false;
        }
        let Some(stream_locator) = stream.locator.as_deref().filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_canonical_test_run_id)
        }) else {
            return false;
        };
        if matches!(
            artifact_override,
            Some(CodexArtifactReplayOverride::Refuse(_))
        ) {
            return false;
        }
        match (reply_locator_override, artifact_override) {
            (Some(CodexReplyLocator::Parsed { path, .. }), _) => stream_locator == path.as_path(),
            (
                Some(
                    CodexReplyLocator::Contradictory
                    | CodexReplyLocator::OverflowedIndentedLocator
                    | CodexReplyLocator::Absent,
                ),
                _,
            )
            | (None, Some(CodexArtifactReplayOverride::Suppress)) => false,
            (None, Some(CodexArtifactReplayOverride::Associate { directory, .. })) => {
                stream_locator == directory.as_path()
            }
            (None, None) => {
                let Some(aggregate) = item.get("aggregatedOutput").and_then(Value::as_str) else {
                    return false;
                };
                let mut reply = CodexLauncherLocator::default();
                reply.append(aggregate, false);
                reply.append("\n", false);
                !reply.has_contradictory_locator() && stream.locator == reply.locator
            }
            (_, Some(CodexArtifactReplayOverride::Refuse(_))) => unreachable!(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe_launch_only_reply(
        &mut self,
        state: &AppState,
        session: &str,
        runtime: &RuntimeToken,
        key: &str,
        item: &Value,
        finished: bool,
        reply_locator_override: Option<&CodexReplyLocator>,
        artifact_override: Option<&CodexArtifactReplayOverride>,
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
        if matches!(
            reply_locator_override,
            Some(CodexReplyLocator::Contradictory | CodexReplyLocator::OverflowedIndentedLocator)
        ) || matches!(
            artifact_override,
            Some(CodexArtifactReplayOverride::Refuse(_))
        ) {
            self.invalidate();
            return;
        }
        match (reply_locator_override, artifact_override) {
            (Some(CodexReplyLocator::Parsed { path, saw_run, .. }), _) => {
                if self
                    .capture
                    .locator
                    .as_ref()
                    .is_some_and(|prior| prior != path)
                {
                    self.capture.invalid = true;
                } else {
                    self.capture.locator = Some(path.clone());
                }
                self.capture.saw_run |= *saw_run;
            }
            (Some(CodexReplyLocator::Absent), _)
            | (None, Some(CodexArtifactReplayOverride::Suppress)) => {
                // Original uncompacted reply had no associable locator or fell
                // back safely on compaction overflow; keep only stream evidence.
            }
            (None, Some(CodexArtifactReplayOverride::Associate { directory, .. })) => {
                if self
                    .capture
                    .locator
                    .as_ref()
                    .is_some_and(|prior| prior != directory)
                {
                    self.capture.invalid = true;
                } else {
                    self.capture.locator = Some(directory.clone());
                }
            }
            (None, None) => {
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
                self.capture.overflow_indented_locator |= snapshot.overflow_indented_locator;
                self.capture.locator = snapshot.locator;
            }
            (
                Some(
                    CodexReplyLocator::Contradictory | CodexReplyLocator::OverflowedIndentedLocator,
                ),
                _,
            )
            | (_, Some(CodexArtifactReplayOverride::Refuse(_))) => unreachable!(),
        }
        if finished && self.capture.has_complete_run_directory() {
            self.capture.append("\n", false);
        }
        if self.capture.has_contradictory_locator() {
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
    fn has_contradictory_locator(&self) -> bool {
        self.invalid || (self.overflow_indented_locator && self.locator.is_some())
    }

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

    fn trimmed_prefix_matches(&self, initial_only: bool) -> bool {
        let prefix = &self.trimmed_prefix[..self.trimmed_prefix_len as usize];
        prefix.starts_with(b"RUN ")
            || (!initial_only
                && (prefix.starts_with(b"STARTED ") || prefix.starts_with(b"results: ")))
    }

    fn record_trimmed_prefix_char(&mut self, character: char) {
        if self.trimmed_prefix_len == 0 && character.is_whitespace() {
            return;
        }
        let len = self.trimmed_prefix_len as usize;
        if len >= self.trimmed_prefix.len() {
            return;
        }
        if character.is_ascii() {
            self.trimmed_prefix[len] = character as u8;
            self.trimmed_prefix_len += 1;
        } else {
            self.trimmed_prefix[len] = 0xff;
            self.trimmed_prefix_len = self.trimmed_prefix.len() as u8;
        }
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
                self.trimmed_prefix_len = 0;
            } else {
                self.record_trimmed_prefix_char(character);
                if self.skipping_line {
                    if !self.overflow_indented_locator && self.trimmed_prefix_matches(initial_only)
                    {
                        self.overflow_indented_locator = true;
                    }
                } else if self.line.len() + character.len_utf8() > TEST_RUN_PATH_MAX_BYTES + 16 {
                    let raw_locator_prefix = self.line.starts_with("RUN ")
                        || (!initial_only
                            && (self.line.starts_with("STARTED ")
                                || self.line.starts_with("results: ")));
                    if raw_locator_prefix {
                        self.invalid = true;
                    } else if self.trimmed_prefix_matches(initial_only) {
                        self.overflow_indented_locator = true;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CodexReplyLocator {
    Absent,
    OverflowedIndentedLocator,
    Contradictory,
    Parsed {
        path: PathBuf,
        saw_run: bool,
        exceeded_base_limit: bool,
    },
}

/// Parses launcher locators from `item["aggregatedOutput"]`.
/// When `allow_large_ordinary` is `false` (any key involving selected
/// ownership), preserves base single-chunk (`<= 256 KiB`) admission by
/// returning `Absent` without scanning aggregates over
/// `CODEX_LOCATOR_CHUNK_LIMIT`.
pub(super) fn codex_reply_locator_status_for(
    item: &Value,
    allow_large_ordinary: bool,
) -> CodexReplyLocator {
    let Some(aggregate) = item.get("aggregatedOutput").and_then(Value::as_str) else {
        return CodexReplyLocator::Absent;
    };
    let exceeded_base_limit = aggregate.len() > CODEX_LOCATOR_CHUNK_LIMIT;
    if exceeded_base_limit && !allow_large_ordinary {
        return CodexReplyLocator::Absent;
    }
    let mut reply = CodexLauncherLocator::default();
    let mut rest = aggregate;
    while !rest.is_empty() && !reply.invalid {
        let mut split = rest.len().min(CODEX_LOCATOR_CHUNK_LIMIT);
        while split > 0 && !rest.is_char_boundary(split) {
            split -= 1;
        }
        let (chunk, tail) = rest.split_at(split);
        reply.append(chunk, false);
        rest = tail;
    }
    reply.append("\n", false);
    if reply.has_contradictory_locator() {
        return CodexReplyLocator::Contradictory;
    }
    let Some(path) = reply.locator else {
        return if reply.overflow_indented_locator {
            CodexReplyLocator::OverflowedIndentedLocator
        } else {
            CodexReplyLocator::Absent
        };
    };
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_canonical_test_run_id)
    {
        CodexReplyLocator::Parsed {
            path,
            saw_run: reply.saw_run,
            exceeded_base_limit,
        }
    } else {
        CodexReplyLocator::Contradictory
    }
}

#[cfg(test)]
#[test]
fn codex_reply_locator_status_parses_large_aggregates_across_utf8_and_line_boundaries() {
    let base = std::env::temp_dir().join("termal-runs");
    let dir_1 = base.join("test-81aa1111-2222-4333-8444-aaaaaaaaaaaa");
    let dir_2 = base.join("test-81bb1111-2222-4333-8444-bbbbbbbbbbbb");
    assert!(dir_1.is_absolute() && dir_2.is_absolute());

    // 1. Multi-byte UTF-8 character ('€', 3 bytes) straddling the 256 KiB
    //    chunk boundary with no locator -> Absent (never Contradictory).
    let mut no_loc_large = "x".repeat(CODEX_LOCATOR_CHUNK_LIMIT - 1);
    no_loc_large.push('€');
    no_loc_large.push_str("\nrunning 3 tests\ntest result: ok. 3 passed");
    assert!(no_loc_large.len() > CODEX_LOCATOR_CHUNK_LIMIT);
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": no_loc_large }), true),
        CodexReplyLocator::Absent
    );

    // 2. Multi-byte UTF-8 character straddling the first 256 KiB boundary AND
    //    a `RUN <dir>` line split right across the second 256 KiB boundary ->
    //    Parsed { saw_run: true, exceeded_base_limit: true } for pure ordinary,
    //    and Absent when selected ownership restricts scanning to <= 256 KiB.
    let run_line = format!("RUN {}", dir_1.display());
    let mut split_run_large = "a".repeat(CODEX_LOCATOR_CHUNK_LIMIT - 1);
    split_run_large.push('€');
    split_run_large.push('\n');
    let target_before_run = 2 * CODEX_LOCATOR_CHUNK_LIMIT - 6;
    while split_run_large.len() + 1 < target_before_run {
        split_run_large.push('b');
    }
    split_run_large.push('\n');
    split_run_large.push_str(&run_line);
    split_run_large.push('\n');
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": split_run_large }), true),
        CodexReplyLocator::Parsed {
            path: dir_1.clone(),
            saw_run: true,
            exceeded_base_limit: true,
        }
    );
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": split_run_large }), false),
        CodexReplyLocator::Absent
    );

    // 3. Contradictory `RUN <dir>` in the tail past 256 KiB -> Contradictory.
    let mut contradictory_tail = format!("RUN {}\n", dir_1.display());
    contradictory_tail.push_str(&"z".repeat(CODEX_LOCATOR_CHUNK_LIMIT + 32));
    contradictory_tail.push('\n');
    contradictory_tail.push_str(&format!("RUN {}\n", dir_2.display()));
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": contradictory_tail }), true),
        CodexReplyLocator::Contradictory
    );

    // 4. Over-cap indented locator lines (`RUN `, `STARTED `, `results: `) in
    //    `aggregatedOutput` and stream capture:
    //    - alone (without a parsed locator) -> `OverflowedIndentedLocator` in
    //      reply (distinguished from ordinary overflowing indented text
    //      `Absent`);
    //    - combined with any parsed locator in either order -> `Contradictory`
    //      across reply, stream, launch-only match, and exact-RUN helpers
    //      (cannot prove exact ownership or release collision protection),
    //      while ordinary over-cap indented text with a parsed locator stays
    //      `Parsed`;
    //    - both `OverflowedIndentedLocator` and `Contradictory` survive >64 KiB
    //      compaction and `!fits_with_evidence` fallback at zero evidence bytes.
    let overcap_run = format!(
        "{}RUN /absolute/path\n",
        " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
    );
    let overcap_started = format!(
        "{}STARTED /absolute/path\n",
        " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
    );
    let overcap_results = format!(
        "{}results: /absolute/path/results.json\n",
        " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
    );
    let overcap_ordinary = format!(
        "{}compiling /absolute/path\n",
        " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
    );
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": overcap_run }), true),
        CodexReplyLocator::OverflowedIndentedLocator
    );
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": overcap_started }), true),
        CodexReplyLocator::OverflowedIndentedLocator
    );
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": overcap_results }), true),
        CodexReplyLocator::OverflowedIndentedLocator
    );
    assert_eq!(
        codex_reply_locator_status_for(&json!({ "aggregatedOutput": overcap_ordinary }), true),
        CodexReplyLocator::Absent
    );
    assert_eq!(
        codex_reply_locator_status_for(
            &json!({ "aggregatedOutput": format!("RUN {}\n{overcap_ordinary}", dir_1.display()) }),
            true
        ),
        CodexReplyLocator::Parsed {
            path: dir_1.clone(),
            saw_run: true,
            exceeded_base_limit: false,
        }
    );
    for contradictory_combo in [
        format!("RUN {}\n{overcap_run}", dir_1.display()),
        format!("{overcap_run}RUN {}\n", dir_1.display()),
        format!("RUN {}\n{overcap_started}", dir_1.display()),
        format!("RUN {}\n{overcap_results}", dir_1.display()),
        format!("STARTED {}\n{overcap_run}", dir_1.display()),
        format!("results: {}/results.json\n{overcap_run}", dir_1.display()),
    ] {
        assert_eq!(
            codex_reply_locator_status_for(
                &json!({ "aggregatedOutput": contradictory_combo }),
                true
            ),
            CodexReplyLocator::Contradictory
        );
    }
    assert_eq!(
        codex_reply_exact_run_locator(
            &json!({ "aggregatedOutput": format!("RUN {}\n{overcap_run}", dir_1.display()) })
        ),
        None
    );
    assert_eq!(
        codex_reply_exact_run_locator(
            &json!({ "aggregatedOutput": format!("{overcap_run}RUN {}\n", dir_1.display()) })
        ),
        None
    );
    // Stream status and launch-only match also treat `locator + overcap` as
    // contradictory in either order while clean `RUN` still matches.
    let make_launch_output = |stream_text: &str| {
        let mut capture = CodexLauncherLocator::default();
        capture.append(stream_text, false);
        CodexLauncherOutput {
            provisional_run: None,
            start: CodexLauncherStart::LaunchOnly {
                execution: "exec-launch-only".to_owned(),
                command: "node scripts/test-launcher.mjs focused --detach".to_owned(),
                generation: 1,
                message_id: "msg-launch-only".to_owned(),
                reused_command: true,
            },
            generation: 1,
            capture,
            declined_clean_empty_lost: false,
        }
    };
    let clean_run_1 = format!("RUN {}\n", dir_1.display());
    let clean_stream = make_launch_output(&clean_run_1);
    assert_eq!(
        clean_stream.observed_stream_status(),
        CodexStreamLocatorStatus::Observed(dir_1.clone())
    );
    assert!(clean_stream.reply_matches_launch(
        &json!({ "aggregatedOutput": clean_run_1 }),
        None,
        None,
    ));
    assert!(!clean_stream.reply_matches_launch(
        &json!({ "aggregatedOutput": clean_run_1 }),
        Some(&CodexReplyLocator::Contradictory),
        None,
    ));
    assert!(!clean_stream.reply_matches_launch(
        &json!({ "aggregatedOutput": format!("RUN {}\n{overcap_run}", dir_1.display()) }),
        None,
        None,
    ));
    assert!(!clean_stream.reply_matches_launch(
        &json!({ "aggregatedOutput": format!("{overcap_run}RUN {}\n", dir_1.display()) }),
        None,
        None,
    ));
    for stream_combo in [
        format!("RUN {}\n{overcap_run}", dir_1.display()),
        format!("{overcap_run}RUN {}\n", dir_1.display()),
    ] {
        let output = make_launch_output(&stream_combo);
        assert_eq!(
            output.observed_stream_status(),
            CodexStreamLocatorStatus::Contradictory
        );
        assert!(!output.reply_matches_launch(
            &json!({ "aggregatedOutput": clean_run_1 }),
            None,
            None,
        ));
    }
    assert_eq!(
        codex_reply_locator_status_for(
            &json!({
                "aggregatedOutput": format!(
                    "RUN {}\nRUN {}\n{overcap_run}",
                    dir_1.display(),
                    dir_2.display()
                )
            }),
            true
        ),
        CodexReplyLocator::Contradictory
    );
    assert_eq!(
        codex_deferred_evidence_bytes(Some(&CodexReplyLocator::OverflowedIndentedLocator), None),
        0
    );
    assert_eq!(
        codex_deferred_evidence_bytes(Some(&CodexReplyLocator::Contradictory), None),
        0
    );
    // `!fits_with_evidence` fallback: force `compact` itself >64 KiB using a
    // large command plus a selected result line (~69 KiB combined) while
    // `compact` with the neutral truncation marker still fits under 64 KiB,
    // confirming both `OverflowedIndentedLocator` and `Contradictory`
    // (`RUN` + over-cap indented `RUN`) survive `!fits_with_evidence`.
    for (req_id, output, expected_status) in [
        (
            "req-overflow-fallback",
            format!(
                "{overcap_run}focused: passed {}\n{}\n",
                "p".repeat(8192),
                "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 2048)
            ),
            CodexReplyLocator::OverflowedIndentedLocator,
        ),
        (
            "req-contradictory-overcap-fallback",
            format!(
                "RUN {}\n{overcap_run}focused: passed {}\n{}\n",
                dir_1.display(),
                "p".repeat(8192),
                "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 2048)
            ),
            CodexReplyLocator::Contradictory,
        ),
    ] {
        let queue = Mutex::new(CodexLaunchQueue::default());
        let oversized_fallback_frame = json!({
            "method": "item/completed",
            "params": {
                "threadId": "thread-overflow-fallback",
                "turnId": "turn-overflow-fallback",
                "item": {
                    "type": "commandExecution",
                    "id": "item-overflow-fallback",
                    "command": format!(
                        "node scripts/test-launcher.mjs focused -- cargo test --lib {}",
                        "x".repeat(CODEX_DEFERRED_TERMINAL_BYTES - 4096)
                    ),
                    "status": "declined",
                    "aggregatedOutput": output,
                }
            }
        });
        let mut seq = 0;
        defer_into_codex_launch_queue(
            &queue,
            &mut seq,
            req_id,
            Some((RuntimeToken::Codex("rt-overflow".to_owned()), 2)),
            true,
            true,
            "item/completed",
            &oversized_fallback_frame,
            true,
            false,
            None,
        );
        let queued_fallback = queue
            .into_inner()
            .expect("fallback queue")
            .frames
            .pop()
            .expect("fallback frame queued");
        assert_eq!(
            queued_fallback.deferred_reply_locator,
            Some(expected_status),
            "!fits_with_evidence fallback must preserve {req_id} locator status"
        );
        assert!(
            queued_fallback.output_cut,
            "!fits_with_evidence fallback must mark output_cut"
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
enum EncodedJsonSize {
    Exact(usize),
    ExceedsLimit,
    SerializeError,
}

struct CappedJsonByteCounter {
    written: usize,
    limit: usize,
    exceeded: bool,
}

impl Write for CappedJsonByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.written);
        if buf.len() > remaining {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "encoded JSON frame exceeds byte limit",
            ));
        }
        self.written += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn measure_json_encoded_bytes_capped(value: &Value, limit: usize) -> EncodedJsonSize {
    let mut counter = CappedJsonByteCounter {
        written: 0,
        limit,
        exceeded: false,
    };
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => EncodedJsonSize::Exact(counter.written),
        Err(_) if counter.exceeded => EncodedJsonSize::ExceedsLimit,
        Err(_) => EncodedJsonSize::SerializeError,
    }
}

const CODEX_TRUNCATED_OUTPUT_MARKER: &str = "[output truncated while awaiting turn confirmation]";
const CODEX_COMPACT_LAUNCHER_EVIDENCE_BYTES: usize = 32 * 1024;
const CODEX_LAUNCHER_RESULT_LINE_LIMIT: usize = 32;

fn codex_launcher_verdict_line(line: &str) -> bool {
    let mut words = line.split_whitespace();
    let Some(verdict) = words.next() else {
        return false;
    };
    if !matches!(verdict, "PASS" | "FAIL") {
        return false;
    }
    if words.next().is_none() {
        return false;
    }
    let Some(exit) = words.next() else {
        return false;
    };
    exit.starts_with("exit=") && words.next().is_none()
}

fn codex_node_result_line_trimmed(line: &str) -> bool {
    if line.starts_with("PASS ") || line.starts_with("FAIL ") {
        return true;
    }
    let Some((name, rest)) = line.split_once(": ") else {
        return false;
    };
    let Some(status) = rest.split_whitespace().next() else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        && matches!(status, "passed" | "failed")
}

fn line_has_strippable_control(raw: &str) -> bool {
    raw.chars()
        .any(|c| c == '\u{1b}' || (c.is_control() && c != '\t'))
}

/// Checks whether a single raw line matches `engram_is_result_line("node", ...)`
/// after stripping terminal escape sequences in bounded memory. Returns `Err(())`
/// when an unclosed escape sequence or oversized control-encoded prefix makes
/// bounded classification incomplete so callers fail closed.
fn codex_node_result_line(raw: &str) -> Result<bool, ()> {
    if !line_has_strippable_control(raw) {
        return Ok(codex_node_result_line_trimmed(raw.trim()));
    }
    const PREFIX_CAP: usize = 512;
    let mut prefix = String::new();
    let mut started = false;
    let mut capped = false;
    let mut chars = raw.chars();
    while let Some(character) = chars.next() {
        match character {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    let mut closed = false;
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Err(());
                    }
                }
                Some(']') => {
                    let mut closed = false;
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            closed = true;
                            break;
                        }
                        if next == '\u{1b}' {
                            if chars.next().is_some() {
                                closed = true;
                            }
                            break;
                        }
                    }
                    if !closed {
                        return Err(());
                    }
                }
                Some(_) => {}
                None => return Err(()),
            },
            '\t' => {
                if started && !capped {
                    if prefix.len() < PREFIX_CAP {
                        prefix.push('\t');
                    } else {
                        capped = true;
                    }
                }
            }
            control if control.is_control() => {}
            other => {
                if !started {
                    if other.is_whitespace() {
                        continue;
                    }
                    started = true;
                }
                if !capped {
                    if prefix.len() + other.len_utf8() <= PREFIX_CAP {
                        prefix.push(other);
                    } else {
                        capped = true;
                    }
                }
            }
        }
    }
    let trimmed = prefix.trim_end();
    if codex_node_result_line_trimmed(trimmed) {
        return Ok(true);
    }
    if capped
        && !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
    {
        return Err(());
    }
    Ok(false)
}

/// Extracts bounded validator and artifact-association evidence lines from a
/// >64 KiB deferred recognized launcher output (including >256 KiB ordinary
/// outputs and contradictory frames with `expected_locator == None`) without
/// allocating a second copy of `body`, duplicating lines, altering original
/// line order, synthesizing locator lines, or fabricating tokens by
/// truncation/normalization. When `expected_locator` is supplied (already
/// proven non-contradictory across the full `body`), preserves the first
/// original matching `RUN ` or `STARTED ` line in source order as well. Falls
/// back to the neutral truncation marker whenever bounded evidence is
/// incomplete so replay never invents `Passed`.
fn compact_deferred_launcher_output(body: &str, expected_locator: Option<&FsPath>) -> String {
    let expected_key = expected_locator.map(|path| test_run_path_key(&path.to_string_lossy()));
    let mut first_run_or_started: Option<(usize, &str)> = None;
    let mut first_verdict: Option<(usize, &str)> = None;
    let mut result_lines: Vec<(usize, &str)> = Vec::new();
    let mut last_results: Option<(usize, &str)> = None;
    for (idx, raw) in body.lines().enumerate() {
        let trimmed = raw.trim();
        if first_run_or_started.is_none()
            && let Some(expected) = expected_key.as_deref()
            && let Some(dir) = trimmed
                .strip_prefix("RUN ")
                .or_else(|| trimmed.strip_prefix("STARTED "))
            && test_run_path_key(dir) == expected
        {
            first_run_or_started = Some((idx, raw));
        }
        if first_verdict.is_none() && codex_launcher_verdict_line(raw) {
            first_verdict = Some((idx, raw));
        }
        if result_lines.len() < CODEX_LAUNCHER_RESULT_LINE_LIMIT {
            match codex_node_result_line(raw) {
                Ok(true) => result_lines.push((idx, raw)),
                Ok(false) => {}
                Err(()) => return CODEX_TRUNCATED_OUTPUT_MARKER.to_owned(),
            }
        } else if line_has_strippable_control(raw) && codex_node_result_line(raw).is_err() {
            return CODEX_TRUNCATED_OUTPUT_MARKER.to_owned();
        }
        if trimmed.strip_prefix("results: ").is_some() {
            last_results = Some((idx, raw));
        }
    }
    let mut selected = result_lines;
    if let Some(locator) = first_run_or_started
        && !selected.iter().any(|(idx, _)| *idx == locator.0)
    {
        selected.push(locator);
    }
    if let Some(verdict) = first_verdict
        && !selected.iter().any(|(idx, _)| *idx == verdict.0)
    {
        selected.push(verdict);
    }
    if let Some(results) = last_results
        && !selected.iter().any(|(idx, _)| *idx == results.0)
    {
        selected.push(results);
    }
    if selected.is_empty() {
        return CODEX_TRUNCATED_OUTPUT_MARKER.to_owned();
    }
    selected.sort_unstable_by_key(|(idx, _)| *idx);
    let total_bytes = selected
        .iter()
        .map(|(_, line)| line.len() + 1)
        .sum::<usize>()
        + CODEX_TRUNCATED_OUTPUT_MARKER.len();
    if total_bytes > CODEX_COMPACT_LAUNCHER_EVIDENCE_BYTES {
        return CODEX_TRUNCATED_OUTPUT_MARKER.to_owned();
    }
    let mut out = String::with_capacity(total_bytes);
    for (_, line) in selected {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(CODEX_TRUNCATED_OUTPUT_MARKER);
    out
}

#[cfg(test)]
#[test]
fn compact_deferred_launcher_output_preserves_order_fail_precedence_and_bounds() {
    let base = std::env::temp_dir().join("termal-runs");
    let run_id = "test-81cc1111-2222-4333-8444-cccccccccccc";
    let run_dir = base.join(run_id);
    let results_path = run_dir.join("results.json");

    // 1. Preserves original RUN, verdict, results, and stage lines in source
    //    order without duplicating lines, appending neutral marker.
    let log_path = run_dir.join("focused.log");
    let mut valid = format!("RUN {}\n", run_dir.display());
    valid.push_str(&"x".repeat(CODEX_LOCATOR_CHUNK_LIMIT + 64));
    valid.push_str(&format!(
        "\nPASS {run_id} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
        results_path.display(),
        log_path.display()
    ));
    let compact = compact_deferred_launcher_output(&valid, Some(run_dir.as_path()));
    assert!(compact.len() <= CODEX_COMPACT_LAUNCHER_EVIDENCE_BYTES);
    let lines: Vec<&str> = compact.lines().collect();
    assert_eq!(
        lines,
        vec![
            format!("RUN {}", run_dir.display()),
            format!("PASS {run_id} exit=0"),
            format!("results: {}", results_path.display()),
            format!("focused: passed exit=0 log={}", log_path.display()),
            CODEX_TRUNCATED_OUTPUT_MARKER.to_owned(),
        ]
    );

    // 1b. Interrupted RUN-only oversized output (no results: or summary) keeps
    //     the original RUN line verbatim for artifact association.
    let interrupted_run_only = format!(
        "RUN {}\n{}\n",
        run_dir.display(),
        "w".repeat(CODEX_LOCATOR_CHUNK_LIMIT + 32)
    );
    assert_eq!(
        compact_deferred_launcher_output(&interrupted_run_only, Some(run_dir.as_path())),
        format!(
            "RUN {}\n{}",
            run_dir.display(),
            CODEX_TRUNCATED_OUTPUT_MARKER
        )
    );

    // 2. Earlier FAIL verdict stays first before a later PASS verdict.
    let fail_then_pass = format!(
        "FAIL {run_id} exit=1\n{}\nPASS {run_id} exit=0\nresults: {}\nfocused: passed exit=0\n",
        "y".repeat(CODEX_LOCATOR_CHUNK_LIMIT + 16),
        results_path.display()
    );
    let compact_fail = compact_deferred_launcher_output(&fail_then_pass, None);
    assert_eq!(
        compact_fail.lines().next(),
        Some(format!("FAIL {run_id} exit=1").as_str())
    );

    // 3. Later invalid `results:` line replaces earlier valid `results:` line.
    let invalid_last_results = format!(
        "PASS {run_id} exit=0\nresults: {}\n{}\nresults: relative/not-absolute.json\n",
        results_path.display(),
        "z".repeat(CODEX_LOCATOR_CHUNK_LIMIT + 16)
    );
    let compact_invalid = compact_deferred_launcher_output(&invalid_last_results, None);
    assert_eq!(
        compact_invalid
            .lines()
            .rev()
            .find(|line| line.starts_with("results: ")),
        Some("results: relative/not-absolute.json")
    );

    // 4. Incomplete evidence exceeding the byte cap or unclosed OSC fails closed.
    let oversized_results = format!(
        "PASS {run_id} exit=0\nresults: /{}\n",
        "a".repeat(CODEX_COMPACT_LAUNCHER_EVIDENCE_BYTES + 64)
    );
    assert_eq!(
        compact_deferred_launcher_output(&oversized_results, None),
        CODEX_TRUNCATED_OUTPUT_MARKER
    );
    let unclosed_osc = format!(
        "\u{1b}]0;unclosed\nPASS {run_id} exit=0\nresults: {}\n",
        results_path.display()
    );
    assert_eq!(
        compact_deferred_launcher_output(&unclosed_osc, None),
        CODEX_TRUNCATED_OUTPUT_MARKER
    );

    // 5. Capped JSON size probe: exact boundary, JSON escaping expansion, and
    //    zero-overflow limits without allocating a full serialized buffer.
    let plain = json!({ "k": "abcd" });
    let exact_len = serde_json::to_vec(&plain).unwrap().len();
    assert_eq!(
        measure_json_encoded_bytes_capped(&plain, exact_len),
        EncodedJsonSize::Exact(exact_len)
    );
    assert_eq!(
        measure_json_encoded_bytes_capped(&plain, exact_len - 1),
        EncodedJsonSize::ExceedsLimit
    );
    let escaped = json!({ "s": "\"\\\n\u{1b}" });
    let escaped_len = serde_json::to_vec(&escaped).unwrap().len();
    assert!(escaped_len > 12);
    assert_eq!(
        measure_json_encoded_bytes_capped(&escaped, escaped_len),
        EncodedJsonSize::Exact(escaped_len)
    );
    assert_eq!(
        measure_json_encoded_bytes_capped(&escaped, escaped_len - 1),
        EncodedJsonSize::ExceedsLimit
    );
    assert_eq!(
        measure_json_encoded_bytes_capped(&plain, 0),
        EncodedJsonSize::ExceedsLimit
    );
    assert_eq!(
        measure_json_encoded_bytes_capped(&plain, usize::MAX),
        EncodedJsonSize::Exact(exact_len)
    );

    // 6. Non-reused deferred terminals keep <=256 KiB bodies intact with
    //    `output_cut = false`, and only truncate with `output_cut = true` above
    //    `CODEX_LOCATOR_CHUNK_LIMIT`.
    let mut calls = CodexLaunchCalls::default();
    let mid_body = format!(
        "RUN {}\n{}\n",
        run_dir.display(),
        "m".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096)
    );
    assert!(mid_body.len() > CODEX_DEFERRED_TERMINAL_BYTES);
    assert!(mid_body.len() <= CODEX_LOCATOR_CHUNK_LIMIT);
    let mid_frame = json!({
        "method": "item/completed",
        "params": {
            "threadId": "thread-nonreused",
            "turnId": "turn-nonreused",
            "item": {
                "type": "commandExecution",
                "id": "item-mid",
                "command": "node scripts/test-launcher.mjs focused -- cargo test --lib ok",
                "cwd": base.to_string_lossy(),
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": mid_body,
            }
        }
    });
    calls.defer("req-mid", "item/completed", &mid_frame, true, true, None);
    let over_body = format!(
        "RUN {}\n{}\n",
        run_dir.display(),
        "o".repeat(CODEX_LOCATOR_CHUNK_LIMIT + 64)
    );
    let over_frame = json!({
        "method": "item/completed",
        "params": {
            "threadId": "thread-nonreused",
            "turnId": "turn-nonreused",
            "item": {
                "type": "commandExecution",
                "id": "item-over",
                "command": "node scripts/test-launcher.mjs focused -- cargo test --lib ok",
                "cwd": base.to_string_lossy(),
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": over_body,
            }
        }
    });
    calls.defer("req-over", "item/completed", &over_frame, true, true, None);
    let queue = calls.pending.lock().unwrap();
    assert_eq!(queue.frames.len(), 2);
    assert!(!queue.frames[0].output_cut);
    assert_eq!(
        queue.frames[0]
            .frame
            .pointer("/params/item/aggregatedOutput"),
        Some(&json!(mid_body))
    );
    assert!(queue.frames[1].output_cut);
    assert_eq!(
        queue.frames[1]
            .frame
            .pointer("/params/item/aggregatedOutput"),
        Some(&json!(CODEX_TRUNCATED_OUTPUT_MARKER))
    );
}

pub(super) fn codex_reply_exact_run_locator(item: &Value) -> Option<PathBuf> {
    codex_reply_locator(item, true)
}

fn codex_reply_locator(item: &Value, initial_only: bool) -> Option<PathBuf> {
    let aggregate = item.get("aggregatedOutput").and_then(Value::as_str)?;
    let mut reply = CodexLauncherLocator::default();
    reply.append(aggregate, initial_only);
    reply.append("\n", initial_only);
    (!reply.has_contradictory_locator())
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
            generation: generation?,
            capture: CodexLauncherLocator::default(),
            declined_clean_empty_lost: false,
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
            generation,
            capture: CodexLauncherLocator::default(),
            declined_clean_empty_lost: false,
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
            if output.capture.has_contradictory_locator() || !had_run && output.capture.saw_run {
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
            if output.capture.has_contradictory_locator() {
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
