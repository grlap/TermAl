// Tests for explicit-ID reported command starts retained across abandon,
// running-command eviction, and turn boundaries without altering active
// in-turn handling or ID-less fallbacks.
//
// Shared helpers live here; scenario groups live in private submodules under
// `src/tests/engram_reported_command_starts/`.
use super::*;

fn session_recorder_with_provenance(
    state: AppState,
    session_id: String,
    provenance: EngramObservationProvenance,
) -> SessionRecorder {
    let mut recorder = SessionRecorder::new(state, session_id);
    recorder.recorder_state.observation_provenance = provenance;
    recorder
}

fn seed_reported_starts_to_limit_minus(
    state: &AppState,
    session_id: &str,
    provider: Agent,
    runtime: Option<RuntimeToken>,
    turn_generation: u64,
    remaining_before_limit: usize,
    prefix: &str,
) {
    let mut inner = state.inner.lock().unwrap();
    let target = ENGRAM_REPORTED_COMMAND_START_LIMIT.saturating_sub(remaining_before_limit);
    let mut i = 0usize;
    while inner
        .engram_reported_command_starts
        .session_entry_count(session_id)
        < target
    {
        let id = format!("{prefix}-{i}");
        inner.engram_reported_command_starts.note_start(
            session_id,
            provider,
            runtime.clone(),
            &id,
            Some(&id),
            turn_generation,
            Some("git status"),
            false,
            false,
            None,
            Vec::new(),
            false,
            None,
            None,
            None,
        );
        i += 1;
    }
}

fn seed_running_worktrees_to_limit_minus_one(state: &AppState, session_id: &str, prefix: &str) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(session_id).unwrap();
    let worktrees = &mut inner.sessions[index].engram.running_command_worktrees;
    let target = ENGRAM_RUNNING_COMMAND_LIMIT.saturating_sub(1);
    let mut i = 0usize;
    while worktrees.len() < target {
        worktrees.push((format!("{prefix}-{i}"), Vec::new()));
        i += 1;
    }
}

/// Retains the specified target keys at the front of `running_command_worktrees`
/// (in their existing order) and pads dummy slots up to
/// `ENGRAM_RUNNING_COMMAND_LIMIT` so delivering `targets.len()` real production
/// command starts evicts every target through `engram_note_command_worktrees`
/// without issuing 64 filler transcript cards.
fn seed_running_worktrees_for_eviction(
    state: &AppState,
    session_id: &str,
    targets: &[&str],
    prefix: &str,
) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(session_id).unwrap();
    let worktrees = &mut inner.sessions[index].engram.running_command_worktrees;
    worktrees.retain(|(key, _)| targets.contains(&key.as_str()));
    assert_eq!(
        worktrees.len(),
        targets.len(),
        "all eviction targets must be present before seeding: {targets:?}"
    );
    let mut i = 0usize;
    while worktrees.len() < ENGRAM_RUNNING_COMMAND_LIMIT {
        worktrees.push((format!("{prefix}-{i}"), Vec::new()));
        i += 1;
    }
}

fn reopen_peer_gate_turn(turn: &EOCheckedTurn) {
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].engram.carried_checks.clear();
        inner.sessions[index].engram.carried_consumed_runs.clear();
    }
    turn.begin("Next peer carried gate.");
}

fn assert_carried_gate_unfenced(turn: &EOCheckedTurn, worktree: &FsPath) {
    let run = finish_run(worktree, "passed", &"f".repeat(64));
    turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "carried gate must not be fenced"
        );
    });
    assert_carried_artifact_custody(turn, &run, true);
}

fn create_synthetic_linked_worktree(parent: &FsPath, name: &str) -> PathBuf {
    let worktree = parent.join(name);
    fs::create_dir_all(&worktree).unwrap();
    fs::write(
        worktree.join(".git"),
        format!("gitdir: ../.git/worktrees/{name}\n"),
    )
    .unwrap();
    worktree
}

fn advance_session_turn_generation(state: &AppState, session_id: &str, generation: u64) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(session_id).unwrap();
    inner.sessions[index].active_turn_generation = generation;
    engram_note_turn_started(&mut inner, index);
}

fn capture_peer_session_trace(
    turn: &EOCheckedTurn,
) -> (EngramControlWorkBinding, EngramRuntimeObservedTurn) {
    turn.record(|record| {
        (
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    })
}

fn apply_peer_session_trace(
    state: &AppState,
    peer_session_id: &str,
    binding: EngramControlWorkBinding,
    mut other_trace: EngramRuntimeObservedTurn,
    host_turn_ref: &str,
    opening_root: Option<&FsPath>,
) {
    other_trace.generation = 1;
    other_trace.host_turn_ref = host_turn_ref.to_owned();
    if let Some(root_path) = opening_root {
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = root_path.to_string_lossy().into_owned();
        }
    }
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(peer_session_id).unwrap();
    inner.sessions[index].engram.work_binding = Some(binding);
    inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
}

fn bind_peer_session_trace(
    turn: &EOCheckedTurn,
    peer_session_id: &str,
    host_turn_ref: &str,
    opening_root: Option<&FsPath>,
) {
    let (binding, other_trace) = capture_peer_session_trace(turn);
    apply_peer_session_trace(
        &turn.state,
        peer_session_id,
        binding,
        other_trace,
        host_turn_ref,
        opening_root,
    );
}

/// Narrow ACP `session/update` notification harness shared across tests that
/// drive `handle_acp_notification` directly. Does not spawn a parked process or
/// attach `SessionRuntime::Acp` unless constructed via `attached` /
/// `attached_with_process`.
struct AcpNotificationPeer {
    state: AppState,
    session_id: String,
    agent: AcpAgent,
    runtime_token: RuntimeToken,
    runtime_state: Arc<Mutex<AcpRuntimeState>>,
    input_tx: mpsc::Sender<AcpRuntimeCommand>,
    _input_rx: mpsc::Receiver<AcpRuntimeCommand>,
    parked: Option<phase_sync::ParkedProcess>,
    acp_turn_state: AcpTurnState,
    recorder: SessionRecorder,
    conv_session_id: Option<String>,
}

impl AcpNotificationPeer {
    fn unattached(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_id: &str,
        turn_generation: u64,
    ) -> Self {
        Self::unattached_with_token(
            state,
            session_id,
            agent,
            RuntimeToken::Acp(runtime_id.to_owned()),
            turn_generation,
        )
    }

    fn unattached_with_token(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_token: RuntimeToken,
        turn_generation: u64,
    ) -> Self {
        let recorder = SessionRecorder::new(state.clone(), session_id.clone());
        Self::build_unattached(
            state,
            session_id,
            agent,
            runtime_token,
            turn_generation,
            recorder,
        )
    }

    fn build_unattached(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_token: RuntimeToken,
        turn_generation: u64,
        recorder: SessionRecorder,
    ) -> Self {
        let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
            observation_turn_generation: Some(turn_generation),
            ..AcpRuntimeState::default()
        }));
        let (input_tx, input_rx) = mpsc::channel();
        Self {
            state,
            session_id,
            agent,
            runtime_token,
            runtime_state,
            input_tx,
            _input_rx: input_rx,
            parked: None,
            acp_turn_state: AcpTurnState::default(),
            recorder,
            conv_session_id: None,
        }
    }

    fn attached(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_id: &str,
        turn_generation: u64,
    ) -> Self {
        let recorder = SessionRecorder::new(state.clone(), session_id.clone());
        Self::attached_with_recorder(
            state,
            session_id,
            agent,
            runtime_id,
            turn_generation,
            recorder,
        )
    }

    fn attached_with_recorder(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_id: &str,
        turn_generation: u64,
        recorder: SessionRecorder,
    ) -> Self {
        let parked = phase_sync::ParkedProcess::spawn();
        let process = parked.process.clone();
        let mut peer = Self::attach_runtime(
            state,
            session_id,
            agent,
            runtime_id,
            turn_generation,
            process,
            recorder,
        );
        peer.parked = Some(parked);
        peer
    }

    fn attached_with_process(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_id: &str,
        turn_generation: u64,
        process: Arc<SharedChild>,
    ) -> Self {
        let recorder = SessionRecorder::new(state.clone(), session_id.clone());
        Self::attach_runtime(
            state,
            session_id,
            agent,
            runtime_id,
            turn_generation,
            process,
            recorder,
        )
    }

    fn attach_runtime(
        state: AppState,
        session_id: String,
        agent: AcpAgent,
        runtime_id: &str,
        turn_generation: u64,
        process: Arc<SharedChild>,
        recorder: SessionRecorder,
    ) -> Self {
        let peer = Self::build_unattached(
            state,
            session_id,
            agent,
            RuntimeToken::Acp(runtime_id.to_owned()),
            turn_generation,
            recorder,
        );
        {
            let mut inner = peer.state.inner.lock().unwrap();
            let index = inner.find_session_index(&peer.session_id).unwrap();
            inner.sessions[index].active_turn_generation = turn_generation;
            inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
                runtime_id: runtime_id.to_owned(),
                agent,
                input_tx: peer.input_tx.clone(),
                #[cfg(windows)]
                process_tree: None,
                process,
                turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
            });
        }
        peer
    }

    fn with_conv_session(mut self, conv_session_id: &str) -> Self {
        self.conv_session_id = Some(conv_session_id.to_owned());
        self.runtime_state.lock().unwrap().current_session_id = Some(conv_session_id.to_owned());
        self
    }

    fn with_gemini_prompt_active(self) -> Self {
        self.runtime_state.lock().unwrap().gemini_prompt_active = true;
        self
    }

    fn parked_process(&self) -> Arc<SharedChild> {
        self.parked
            .as_ref()
            .expect("peer owns a parked process")
            .process
            .clone()
    }

    fn send_update(&mut self, update: Value) {
        let payload = match &self.conv_session_id {
            Some(conv_id) => json!({ "params": { "sessionId": conv_id, "update": update } }),
            None => json!({ "params": { "update": update } }),
        };
        handle_acp_notification(
            "session/update",
            &payload,
            &self.state,
            &self.session_id,
            &self.runtime_token,
            &self.runtime_state,
            &self.input_tx,
            &mut self.acp_turn_state,
            &mut self.recorder,
            self.agent,
        )
        .unwrap();
    }

    fn advance_turn(&self, generation: u64) {
        advance_session_turn_generation(&self.state, &self.session_id, generation);
        self.runtime_state
            .lock()
            .unwrap()
            .observation_turn_generation = Some(generation);
    }

    fn running_worktrees(&self, key: &str) -> Option<Vec<Option<String>>> {
        let inner = self.state.inner.lock().unwrap();
        let index = inner.find_session_index(&self.session_id).unwrap();
        inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(tracked_key, _)| tracked_key == key)
            .map(|(_, worktrees)| worktrees.clone())
    }
}

#[path = "engram_reported_command_starts/acp_bound_slots_and_placeholders.rs"]
mod acp_bound_slots_and_placeholders;
#[path = "engram_reported_command_starts/acp_descriptions_and_contradictions.rs"]
mod acp_descriptions_and_contradictions;
#[path = "engram_reported_command_starts/acp_late_placement_and_reinstatement.rs"]
mod acp_late_placement_and_reinstatement;
#[path = "engram_reported_command_starts/acp_test_runs_and_launcher_plans.rs"]
mod acp_test_runs_and_launcher_plans;
#[path = "engram_reported_command_starts/codex_router.rs"]
mod codex_router;
#[path = "engram_reported_command_starts/core_lifecycle.rs"]
mod core_lifecycle;
