// `StateInner` implementation bulk: everything between the boot
// helpers (in `boot.rs`) and the core type / constructor /
// persist-revision helpers in the module's other files.
//
// What lives here:
//
// - **CRUD primitives**: `StateInner::create_project` and
//   `StateInner::create_session` are the under-lock constructors
//   that actually append rows to the `projects` and `sessions`
//   vectors. The `AppState::create_session` public surface in
//   `session/crud.rs` is a thin wrapper that resolves defaults,
//   refreshes the readiness cache, and then calls these.
//
// - **Codex thread discovery**:
//   `ignore_discovered_codex_thread` / `allow_discovered_codex_thread`
//   (user explicitly hides/unhides imported threads).
//
// - **Session-array primitives**: `next_message_id` + `next_mutation_stamp`
//   counters, the `session_mut*` accessors that bump `mutation_stamp`
//   on every hand-out (load-bearing for persist-delta correctness),
//   `push_session` / `remove_session_at` / `retain_sessions`, and
//   the persist-delta planner which the persist thread drains each tick
//   to write only sessions that have changed since its last watermark.
//
// - **Finders**: `find_session_index` (all internal sessions),
//   `find_visible_session_index` (user-facing only), `find_remote_session_index`,
//   `find_remote_orchestrator_index`, `find_project`, `find_remote`,
//   `find_project_for_workdir`. The "visible" filter is a recurring
//   gotcha — most API routes should not operate on internal records.
//
// The `#[warn(dead_code)]` exemption on `session_mut` and
// `stamp_session_at_index` is intentional: both are test-only
// helpers retained for mutation-stamp regression coverage. Keeping
// them callable from `#[cfg(test)]` code without a `#[cfg(test)]`
// gate here lets the shared helper stay one definition.

use crate::MessageSequence;
use crate::acceptance::{EngramNamedRootSettledKey, record_settled_named_root_continuation};
use crate::claude::ClaudeOutstandingWork;
use crate::codex::codex_discovery_scope_contains;
use crate::coordination::instructions::SessionRoleNoticeState;
use crate::delegations::DELEGATED_CHILD_SESSION_MARKER;
use crate::engram::host_adapter::EngramSessionState;
use crate::engram::named_root::engram_run_retired;
use crate::engram::named_root::{EngramRootRetirement, engram_root_journal};
use crate::engram::source::{
    engram_end_orphaned_work_source_roots, source_observation_removal_set,
};
use crate::engram::turn_checks::EngramHost;
use crate::engram::unadmitted::{
    engram_plan_terminal_closing_job_eviction, mark_closing_focus_row_refused,
};
use crate::federation::mailbox::new_federation_native_creation_id;
use crate::gemini::{GEMINI_PROVIDER_DEFAULT_EFFORT, GeminiReasoning};
use crate::mailboxes::MailboxContinuationCoverage;
use crate::messages::detach_retained_session_messages;
use crate::opencode::OPENCODE_CONFIG_AUTO;
use crate::paths::{
    dedupe_project_name, default_project_name, normalize_optional_identifier,
    normalize_user_facing_path,
};
use crate::persist::persist_collect_locked;
use crate::persist::{PersistedSessionRecord, PersistedState};
use crate::project_environment::{AppliedProjectEnvironment, ProjectEnvironment};
use crate::prompt_queue::ProviderHandoffObservations;
use crate::session::{SessionBodySequence, SessionRuntime};
use crate::state::{
    PersistCandidateMaterialization, PersistDelegationCandidate, PersistDelta, PersistDeltaPlan,
    PersistSessionCandidate, SessionRecord, StateInner, StateMutex,
};
use crate::turns::{
    LOCAL_REMOTE_ID, RemoteConfig, default_cursor_mode, default_gemini_approval_mode,
};
use crate::wire::{
    Agent, Author, DelegationRecord, KimiMode, Message, Project, Session, SessionStatus,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path as FsPath;
use std::sync::Arc;
use uuid::Uuid;

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_RETAIN_SESSIONS_INDEX_REBUILDS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TestPersistDeltaPlanStats {
    pub(crate) session_scans: usize,
    pub(crate) delegation_scans: usize,
    pub(crate) hidden_retention_passes: usize,
    pub(crate) session_index_rebuilds: usize,
    pub(crate) cold_trim_delegation_visits: usize,
    pub(crate) delegation_index_position_visits: usize,
    pub(crate) linear_session_lookups: usize,
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_PERSIST_DELTA_PLAN_STATS: std::cell::Cell<TestPersistDeltaPlanStats> =
        const { std::cell::Cell::new(TestPersistDeltaPlanStats {
            session_scans: 0,
            delegation_scans: 0,
            hidden_retention_passes: 0,
            session_index_rebuilds: 0,
            cold_trim_delegation_visits: 0,
            delegation_index_position_visits: 0,
            linear_session_lookups: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn record_persist_delta_plan_stat(update: impl FnOnce(&mut TestPersistDeltaPlanStats)) {
    TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| {
        let mut stats = cell.get();
        update(&mut stats);
        cell.set(stats);
    });
}

/// Returns the privacy-safe default label for a session id. Keeping this
/// contract next to `create_session` lets startup import/migration paths reuse
/// the exact same label instead of reconstructing `{agent} {number}`.
pub(crate) fn generated_session_name(agent: Agent, session_id: &str) -> String {
    session_id
        .strip_prefix("session-")
        .filter(|suffix| {
            !suffix.is_empty() && suffix.chars().all(|candidate| candidate.is_ascii_digit())
        })
        .map(|suffix| format!("{} {suffix}", agent.name()))
        .unwrap_or_else(|| format!("{} session", agent.name()))
}

impl StateInner {
    /// Appends a new [`Project`] record to `self.projects` and
    /// returns a clone. The public `AppState::create_project` in
    /// `session/crud.rs` handles remote proxying, workdir
    /// normalization, idempotence checks, and broadcast; this helper
    /// is the under-lock critical-section.
    pub(crate) fn create_project(
        &mut self,
        name: Option<String>,
        root_path: String,
        remote_id: String,
    ) -> Project {
        if let Some(existing) = self
            .projects
            .iter()
            .find(|project| project.remote_id == remote_id && project.root_path == root_path)
            .cloned()
        {
            return existing;
        }

        // Project ids cross the termal.sqlite / coordination.sqlite boundary:
        // the latter can outlive a restored or freshly recreated primary
        // database. Give every newly created project a collision-resistant
        // identity so it cannot inherit an unrelated board scope or deletion
        // fence.
        let project_id = loop {
            let candidate = format!("project-{}", Uuid::new_v4());
            if self.projects.iter().all(|project| project.id != candidate) {
                break candidate;
            }
        };
        let base_name = name.unwrap_or_else(|| default_project_name(&root_path));
        let project = Project {
            id: project_id,
            name: dedupe_project_name(&self.projects, &base_name),
            root_path,
            remote_id,
            remote_project_id: None,
            environment: ProjectEnvironment::default(),
            engram: None,
            engram_cleanup_warning: None,
        };
        if project.remote_id == LOCAL_REMOTE_ID {
            self.note_workspace_watch_root(FsPath::new(&project.root_path));
        }
        self.projects.push(project.clone());
        project
    }

    pub(crate) fn note_workspace_watch_root(&self, root: &FsPath) {
        let normalized = normalize_user_facing_path(root);
        if normalized.as_os_str().is_empty() {
            return;
        }
        self.workspace_watch_live_roots
            .lock()
            .expect("workspace live watch roots mutex poisoned")
            .insert(normalized);
    }

    pub(crate) fn invalidate_workspace_watch_roots(&self) {
        self.workspace_watch_live_roots
            .lock()
            .expect("workspace live watch roots mutex poisoned")
            .invalidate();
    }

    /// Appends a new [`SessionRecord`] to `self.sessions`. Callers
    /// outside this file go through [`AppState::create_session`] in
    /// `session/crud.rs`, which resolves defaults, pre-refreshes the
    /// readiness cache, and broadcasts. This helper is the under-
    /// lock critical-section that actually builds the record +
    /// appends it.
    pub(crate) fn create_session(
        &mut self,
        agent: Agent,
        name: Option<String>,
        workdir: String,
        project_id: Option<String>,
        model: Option<String>,
    ) -> SessionRecord {
        let number = self.next_session_number;
        self.next_session_number = self
            .next_session_number
            .checked_add(1)
            .expect("session identity space exhausted");
        let session_id = format!("session-{number}");
        let session_name =
            name.unwrap_or_else(|| generated_session_name(agent, session_id.as_str()));
        let session_model =
            model.unwrap_or_else(|| self.preferences.default_model_for_agent(agent));
        let opencode_model = agent
            .supports_opencode_settings()
            .then(|| session_model.clone());

        let record = SessionRecord {
            federation_mailbox_binding: None,
            federation_automatic_mailbox_binding: None,
            federation_retired_automatic_mailbox_bindings: Vec::new(),
            federation_native_creation_id: new_federation_native_creation_id(),
            mirrored_mailbox_participant_id: None,
            session_role_notice: SessionRoleNoticeState::default(),
            codex_delegation_release: None,
            codex_terminal_archive: None,
            active_codex_approval_policy: None,
            active_codex_reasoning_effort: None,
            active_codex_sandbox_mode: None,
            restart_recovery: None,
            active_turn_generation: 0,
            human_prompt_turn: None,
            mailbox_continuations: MailboxContinuationCoverage::default(),
            active_turn_mailbox_notification: None,
            active_turn_start_message_count: None,
            file_change_tracking: None,
            active_turn_file_changes: BTreeMap::new(),
            active_turn_file_change_grace_deadline: None,
            unmediated_claude_turn: None,
            adopted_claude_turn_generation: None,
            claude_outstanding: ClaudeOutstandingWork::default(),
            pending_launcher_outputs: Default::default(),
            unassigned_claude_observations: VecDeque::new(),
            agent_commands: Vec::new(),
            codex_approval_policy: self.preferences.default_codex_approval_policy,
            codex_reasoning_effort: self.preferences.default_codex_reasoning_effort,
            codex_sandbox_mode: self.preferences.default_codex_sandbox_mode,
            codex_thread_profile: None,
            codex_thread_account_generation: None,
            external_session_id: None,
            gemini_conversation: None,
            gemini_conversation_generation: 0,
            durable_gemini_conversation: None,
            gemini_override_reservation: None,
            pending_claude_approvals: HashMap::new(),
            pending_claude_user_inputs: HashMap::new(),
            pending_codex_approvals: HashMap::new(),
            pending_codex_user_inputs: HashMap::new(),
            pending_codex_mcp_elicitations: HashMap::new(),
            pending_codex_app_requests: HashMap::new(),
            pending_acp_approvals: HashMap::new(),
            pending_acp_approval_order: VecDeque::new(),
            queued_prompts: VecDeque::new(),
            cancelled_typed_mailbox_messages: BTreeSet::new(),
            queued_peer_messages: HashMap::new(),
            queued_prompt_durability_holds: BTreeMap::new(),
            prompt_deliveries: Default::default(),
            last_delivery_sequence: 0,
            live_prompt_attempts: Default::default(),
            wait_prompt_ids: Default::default(),
            human_queue_choices: BTreeMap::new(),
            provider_handoff_observations: ProviderHandoffObservations::default(),
            message_start_index: 0,
            message_positions: HashMap::new(),
            remote_id: None,
            remote_session_id: None,
            runtime: SessionRuntime::None,
            project_environment: AppliedProjectEnvironment::default(),
            engram_mcp_installed: None,
            runtime_reset_required: false,
            codex_mcp_config_refresh_pending: false,
            #[cfg(windows)]
            retained_dedicated_owners: Vec::new(),
            engram_mcp_runtime_quarantined: false,
            orchestrator_auto_dispatch_blocked: false,
            queue_pause_reason: None,
            turn_failure_kind: None,
            provider_capacity_retry: None,
            codex_terminal_identity_unresolved: false,
            runtime_stop_in_progress: false,
            runtime_stop_owner: None,
            runtime_stop_generation: 0,
            auto_dispatch_pause_epoch: 0,
            operator_stop_generation: 0,
            engram_mcp_revocation_pending: false,
            deferred_stop_callbacks: Vec::new(),
            in_flight_boot_workflow_retries: HashMap::new(),
            boot_leading_mailbox_retry: crate::turn::BootLeadingMailboxRetryState::Unused,
            orphan_error_recovery_eligible: false,
            active_wait_carrier_dedicated_reset: None,
            engram: EngramSessionState::default(),
            hidden: false,
            // Freshly created records start unstamped; the call path
            // immediately inserts this record and then the caller routes
            // subsequent edits through `session_mut*`, which bumps the
            // stamp as soon as a mutation happens.
            body_sequence: SessionBodySequence::default(),
            mutation_stamp: 0,
            persist_incarnation: Arc::new(()),
            prompt_history_mutation_stamp: 0,
            session: Session {
                body_seq: None,
                body_seq_epoch: None,
                id: session_id,
                name: session_name,
                role: None,
                emoji: agent.avatar().to_owned(),
                agent,
                workdir,
                project_id,
                remote_id: None,
                model: session_model,
                model_options: Vec::new(),
                approval_policy: None,
                reasoning_effort: None,
                codex_fast_mode: false,
                sandbox_mode: None,
                cursor_mode: agent
                    .supports_cursor_mode()
                    .then_some(default_cursor_mode()),
                claude_approval_mode: agent
                    .supports_claude_approval_mode()
                    .then_some(self.preferences.default_claude_approval_mode),
                claude_effort: agent
                    .supports_claude_approval_mode()
                    .then_some(self.preferences.default_claude_effort),
                gemini_approval_mode: agent
                    .supports_gemini_approval_mode()
                    .then_some(default_gemini_approval_mode()),
                opencode_model,
                opencode_approval_mode: agent
                    .supports_opencode_settings()
                    .then_some(self.preferences.default_opencode_approval_mode),
                opencode_effort: agent
                    .supports_opencode_settings()
                    .then(|| OPENCODE_CONFIG_AUTO.to_owned()),
                opencode_current_effort: None,
                opencode_effort_options: Vec::new(),
                // A new Kimi session starts from the app defaults: the TermAl
                // approval policy, and the reasoning effort unless it is `auto`.
                kimi_effort: (agent == Agent::Kimi)
                    .then(|| self.preferences.default_kimi_effort.trim().to_owned())
                    .filter(|effort| !effort.is_empty() && effort != "auto"),
                kimi_current_effort: None,
                kimi_effort_options: Vec::new(),
                gemini_reasoning: GeminiReasoning {
                    inherited: (agent == Agent::Gemini)
                        .then(|| self.preferences.default_gemini_effort.clone())
                        .filter(|value| value != GEMINI_PROVIDER_DEFAULT_EFFORT),
                    ..GeminiReasoning::default()
                },
                kimi_approval_mode: (agent == Agent::Kimi)
                    .then_some(self.preferences.default_kimi_approval_mode),
                kimi_mode: (agent == Agent::Kimi).then_some(KimiMode::Default),
                kimi_current_mode: None,
                opencode_mode: agent
                    .supports_opencode_settings()
                    .then(|| OPENCODE_CONFIG_AUTO.to_owned()),
                opencode_current_mode: None,
                opencode_mode_options: Vec::new(),
                external_session_id: None,
                agent_commands_revision: 0,
                codex_thread_state: None,
                live_activity: None,
                status: SessionStatus::Idle,
                preview: "Ready for a prompt.".to_owned(),
                messages: MessageSequence::default(),
                prompt_history: Vec::new(),
                prompt_history_redacted: false,
                messages_loaded: true,
                message_count: 0,
                markers: Vec::new(),
                pending_prompts: Vec::new(),
                prompt_deliveries: Default::default(),
                provider_handoffs: Vec::new(),
                provider_handoff_history: None,
                queue_paused: false,
                provider_capacity_waiting: false,
                source_tracking_recovery: false,
                queue_projection_hash: None,
                session_mutation_stamp: None,
                parent_delegation_id: None,
                mirrored_delegation_child: false,
            },
        };

        let mut record = record;
        if record.session.agent.supports_codex_prompt_settings() {
            record.session.approval_policy = Some(record.codex_approval_policy);
            record.session.reasoning_effort = Some(record.codex_reasoning_effort);
            record.session.sandbox_mode = Some(record.codex_sandbox_mode);
        } else if record.session.agent.supports_claude_approval_mode() {
            record.session.claude_approval_mode =
                Some(self.preferences.default_claude_approval_mode);
            record.session.claude_effort = Some(self.preferences.default_claude_effort);
        }

        self.push_session(record.clone());
        record
    }

    /// Backfills the child-session parent pointer from persisted delegation
    /// records. This keeps older SQLite rows hidden in session lists even if
    /// the `Session` row predates `parent_delegation_id`. As a fallback, also
    /// recover the link from the delegated-child marker persisted in the child
    /// prompt; this handles historical rows where the child session survived
    /// but the dedicated delegation table row did not.
    ///
    /// `session_mut_by_index` eagerly bumps the mutation stamp, so this repair
    /// only calls it after deciding the row must change.
    pub(crate) fn repair_delegation_child_session_links(&mut self) {
        let links = self
            .delegations
            .iter()
            .map(|delegation| (delegation.child_session_id.clone(), delegation.id.clone()))
            .collect::<BTreeMap<_, _>>();

        self.repair_delegation_child_session_links_with(links);
    }

    pub(crate) fn repair_delegation_child_session_links_with(
        &mut self,
        mut links: BTreeMap<String, String>,
    ) {
        for record in &self.sessions {
            if !record.is_local_session() || links.contains_key(&record.session.id) {
                continue;
            }
            if let Some(delegation_id) = delegation_id_from_child_session_marker(record) {
                links.insert(record.session.id.clone(), delegation_id);
            }
        }

        for child_index in 0..self.sessions.len() {
            // The owning host classifies a proxy. A cached bootstrap can
            // contain an upstream session id equal to this host's proxy id.
            if !self.sessions[child_index].is_local_session() {
                continue;
            }
            let child_session_id = self.sessions[child_index].session.id.clone();
            let expected_delegation_id = links.get(&child_session_id);
            if let Some(delegation_id) = expected_delegation_id {
                if self.sessions[child_index]
                    .session
                    .parent_delegation_id
                    .as_deref()
                    == Some(delegation_id.as_str())
                {
                    continue;
                }
                if let Some(record) = self.session_mut_by_index(child_index) {
                    record.session.parent_delegation_id = Some(delegation_id.clone());
                }
                continue;
            }

            let has_invalid_parent_id = self.sessions[child_index]
                .session
                .parent_delegation_id
                .as_deref()
                .is_some_and(|delegation_id| !is_valid_delegation_marker_id(delegation_id));
            if !has_invalid_parent_id {
                continue;
            }
            // Marker-derived links use the same validator. Clearing only invalid
            // ids preserves legitimate-looking parent ids that may be repaired
            // once their delegation row returns.
            if let Some(record) = self.session_mut_by_index(child_index) {
                record.session.parent_delegation_id = None;
            }
        }
    }

    /// Adds a Codex `threadId` to the user's ignore list so it is
    /// skipped on subsequent startup discovery scans (see
    /// `boot.rs::import_discovered_codex_threads`).
    pub(crate) fn ignore_discovered_codex_thread(&mut self, thread_id: Option<&str>) {
        if let Some(thread_id) = normalize_optional_identifier(thread_id) {
            self.ignored_discovered_codex_thread_ids
                .insert(thread_id.to_owned());
        }
    }

    /// Removes a Codex `threadId` from the ignore list so the next
    /// discovery scan re-imports it as a resumeable session.
    pub(crate) fn allow_discovered_codex_thread(&mut self, thread_id: Option<&str>) {
        if let Some(thread_id) = normalize_optional_identifier(thread_id) {
            self.ignored_discovered_codex_thread_ids.remove(thread_id);
        }
    }

    /// Returns the next message ID.
    pub(crate) fn next_message_id(&mut self) -> String {
        let id = format!("message-{}", self.next_message_number);
        self.next_message_number = self
            .next_message_number
            .checked_add(1)
            .expect("message identity space exhausted");
        id
    }

    /// Returns a fresh monotonic mutation stamp.
    ///
    /// Every `session_mut*` helper calls this before handing out mutable
    /// access to a `SessionRecord`. The persist thread compares each
    /// record's `mutation_stamp` against its watermark to identify the
    /// exact subset of sessions that changed since the last successful
    /// persist, so a `commit_locked` on one session no longer re-
    /// serializes every other session row.
    pub(crate) fn next_mutation_stamp(&mut self) -> u64 {
        self.last_mutation_stamp = self.last_mutation_stamp.saturating_add(1);
        self.last_mutation_stamp
    }

    pub(crate) fn mark_delegation_mutated(&mut self, delegation_index: usize) -> Option<u64> {
        let record = self.delegations.get(delegation_index)?;
        let delegation_id = record.id.clone();
        self.delegation_catalog_children
            .get_mut()
            .expect("catalog child index poisoned")
            .observe(
                &delegation_id,
                &record.parent_session_id,
                &record.child_session_id,
                delegation_index,
            );
        Some(self.mark_delegation_id_mutated(delegation_id))
    }

    pub(crate) fn mark_delegation_id_mutated(&mut self, delegation_id: String) -> u64 {
        let stamp = self.next_mutation_stamp();
        if let Some(previous) = self
            .delegation_mutation_stamps
            .insert(delegation_id.clone(), stamp)
        {
            self.delegation_stamps_by_stamp
                .remove(&(previous, delegation_id.clone()));
        }
        self.delegation_stamps_by_stamp
            .insert((stamp, delegation_id));
        stamp
    }

    pub(crate) fn record_removed_delegation(&mut self, delegation_id: String) {
        self.delegation_catalog_children
            .get_mut()
            .expect("catalog child index poisoned")
            .remove(&delegation_id);
        let stamp = self.next_mutation_stamp();
        if let Some(previous) = self.delegation_mutation_stamps.remove(&delegation_id) {
            self.delegation_stamps_by_stamp
                .remove(&(previous, delegation_id.clone()));
        }
        self.review_packet_retention_failures
            .retain(|(_, delegation, _), _| *delegation != delegation_id);
        self.delegation_review_recovery_probe_generations
            .remove(&delegation_id);
        self.removed_delegation_ids.insert(delegation_id, stamp);
    }

    pub(crate) fn restore_drained_delegation_tombstones(
        &mut self,
        tombstones: &BTreeMap<String, u64>,
    ) {
        for (delegation_id, stamp) in tombstones {
            self.removed_delegation_ids
                .entry(delegation_id.clone())
                .and_modify(|existing| *existing = (*existing).max(*stamp))
                .or_insert(*stamp);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn remove_delegation_at(&mut self, index: usize) -> DelegationRecord {
        let record = self.delegations.remove(index);
        self.delegation_catalog_children
            .get_mut()
            .expect("catalog child index poisoned")
            .removed_at(index);
        self.record_removed_delegation(record.id.clone());
        self.rebuild_running_read_only_delegations();
        record
    }

    /// Stamps the session at `index` with the next mutation stamp.
    ///
    /// Use when the caller already has the index (e.g., from a loop or a
    /// prior `find_session_index`) and needs to re-stamp the slot
    /// WITHOUT using the resulting `&mut SessionRecord`. Production
    /// callers: `import_discovered_codex_threads` in `boot.rs`,
    /// which swaps an owned record into the slot via `*slot = record`,
    /// then re-stamps the slot so the SQLite
    /// delta persist picks up the row. Returns the assigned stamp,
    /// or `None` if the index is out of bounds.
    /// Records a session's mutation stamp in both the record and the secondary
    /// dirty-stamp index so `collect_persist_delta_plan` selects only sessions
    /// that advanced past its watermark.
    pub(crate) fn set_session_mutation_stamp_at_index(&mut self, index: usize, stamp: u64) {
        let Some(record) = self.sessions.get_mut(index) else {
            return;
        };
        let session_id = record.session.id.clone();
        self.published_session_waits
            .get_mut()
            .expect("published session waits mutex poisoned")
            .touch(&session_id);
        record.mutation_stamp = stamp;
        self.last_mutation_stamp = self.last_mutation_stamp.max(stamp);
        if let Some(previous) = self.session_mutation_stamps.remove(&session_id) {
            self.session_stamps_by_stamp
                .remove(&(previous, session_id.clone()));
        }
        if stamp > 0 {
            self.session_mutation_stamps
                .insert(session_id.clone(), stamp);
            self.session_stamps_by_stamp.insert((stamp, session_id));
        }
    }

    fn clear_session_mutation_stamp(&mut self, session_id: &str) {
        if let Some(previous) = self.session_mutation_stamps.remove(session_id) {
            self.session_stamps_by_stamp
                .remove(&(previous, session_id.to_owned()));
        }
    }

    /// Replaces the session sequence on rollback and rebuilds the dirty-stamp
    /// and positional indexes together so restored pending writes are never
    /// dropped by range-based persist delta planning.
    pub(crate) fn replace_sessions_for_rollback(&mut self, sessions: crate::SessionSequence) {
        self.sessions = sessions;
        self.session_mutation_stamps.clear();
        self.session_stamps_by_stamp.clear();
        self.session_id_index
            .get_mut()
            .expect("session id index poisoned")
            .rebuild(&self.sessions);
        for record in &self.sessions {
            if record.hidden {
                self.hidden_retention_dirty = true;
            }
            if record.mutation_stamp > 0 {
                let id = record.session.id.clone();
                self.last_mutation_stamp = self.last_mutation_stamp.max(record.mutation_stamp);
                self.session_mutation_stamps
                    .insert(id.clone(), record.mutation_stamp);
                self.session_stamps_by_stamp
                    .insert((record.mutation_stamp, id));
            }
        }
    }

    pub(crate) fn stamp_session_at_index(&mut self, index: usize) -> Option<u64> {
        // Bounds check before the stamp so an OOB miss does not burn a
        // mutation stamp with no record to attach it to. Advancing
        // `last_mutation_stamp` without a matching record would grow the
        // global watermark gap by one per miss and break the invariant
        // "stamp implies an actual mutation".
        if index >= self.sessions.len() {
            return None;
        }
        let stamp = self.next_mutation_stamp();
        self.set_session_mutation_stamp_at_index(index, stamp);
        Some(stamp)
    }

    /// Finds a session by id and returns mutable access, stamping the
    /// record so the persist thread picks up the mutation on its next
    /// tick. Returns `None` if no session matches.
    ///
    /// Only called from tests today — retained for mutation-stamp
    /// regression coverage. Production code uses
    /// [`StateInner::session_mut_by_index`] after an explicit
    /// `find_session_index` to make the visibility filter explicit.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn session_mut(&mut self, session_id: &str) -> Option<&mut SessionRecord> {
        let index = self.find_session_index(session_id)?;
        let stamp = self.next_mutation_stamp();
        self.set_session_mutation_stamp_at_index(index, stamp);
        self.sessions.get_mut(index)
    }

    /// Read-only indexed access, the mirror of
    /// [`Self::session_mut_by_index`] without the stamp bump.
    ///
    /// Use when a caller needs to inspect a field (e.g. compare an
    /// incoming value to the current one and return early on no
    /// change) before deciding whether to mutate. The `session_mut*`
    /// helpers stamp eagerly — they hand out a `&mut` borrow and
    /// can't know whether the caller will actually change anything
    /// — so a check-then-early-return caller using `session_mut*`
    /// permanently marks the session dirty and forces
    /// persist-delta planner to re-serialize its row on the next
    /// tick. Reading through this helper first keeps the stamp
    /// unchanged on the no-op path. Callers that decide to mutate
    /// after the read should re-borrow via `session_mut_by_index`
    /// to pick up a fresh stamp.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn session_by_index(&self, index: usize) -> Option<&SessionRecord> {
        self.sessions.get(index)
    }

    /// Like [`StateInner::session_mut`] but indexed directly. Returns
    /// `None` for out-of-bounds indices without advancing
    /// `last_mutation_stamp`. Callers should still obtain the index via
    /// `find_session_index` / `find_visible_session_index` where
    /// possible — the `None` return exists to keep the helper sound on
    /// stale indices, not to make "guess the index" patterns ergonomic.
    pub(crate) fn session_mut_by_index(&mut self, index: usize) -> Option<&mut SessionRecord> {
        // Bounds check before the stamp — see `stamp_session_at_index`
        // for the rationale. The by-id `session_mut` is already safe
        // because `find_session_index` short-circuits on miss before
        // `next_mutation_stamp` runs.
        if index >= self.sessions.len() {
            return None;
        }
        let stamp = self.next_mutation_stamp();
        self.set_session_mutation_stamp_at_index(index, stamp);
        self.sessions.get_mut(index)
    }

    /// Records that a session id has been removed from `sessions` since
    /// the last persist tick. Drained by the persist thread and applied
    /// as targeted `DELETE` statements so removed rows do not linger in
    /// SQLite after the move to delta persistence.
    pub(crate) fn record_removed_session(&mut self, session_id: String) {
        if !session_id.is_empty() {
            self.engram_reported_command_starts
                .remove_session(&session_id);
            self.clear_session_mutation_stamp(&session_id);
            self.published_session_waits
                .get_mut()
                .expect("published session waits mutex poisoned")
                .touch(&session_id);
            self.invalidate_workspace_watch_roots();
            let retired_bindings = self
                .engram_work_source_roots
                .iter()
                .filter(|root| root.named_by_session == session_id)
                .filter_map(|root| {
                    engram_root_journal(
                        &self.engram_named_root_journal,
                        &root.store,
                        &root.claim_id,
                    )
                    .and_then(|journal| journal.read_binding.clone())
                    .map(|binding| (root.store.clone(), binding))
                })
                .collect::<Vec<_>>();
            for (store, binding) in retired_bindings {
                if let Some(history) = self.engram_work_naming_history.find_mut(|history| {
                    history.store == store && history.work_id == binding.work_id
                }) {
                    history.retain_recovery_run(&binding);
                }
            }
            for root in &self.engram_work_source_roots {
                if root.named_by_session == session_id {
                    if let Some(journal_index) =
                        self.engram_named_root_journal.iter().position(|journal| {
                            journal.store == root.store && journal.claim_id == root.claim_id
                        })
                    {
                        // A retired run's journal was settled with it and
                        // stays settled (engram/named_root/retained_runs.rs).
                        let should_retire = !self.engram_named_root_journal[journal_index]
                            .read_binding
                            .as_ref()
                            .is_some_and(|binding| {
                                engram_run_retired(
                                    &self.engram_work_naming_history,
                                    &self.engram_named_root_journal[journal_index].store,
                                    binding,
                                )
                            });
                        if should_retire {
                            self.engram_named_root_journal[journal_index]
                                .retire(EngramRootRetirement::NamingSessionRemoved);
                        }
                    }
                }
            }
            // Live removal revokes local selection only. It is not a restore
            // observation and supplies no remote Ended event.
            engram_end_orphaned_work_source_roots(&mut self.engram_work_source_roots, |named_by| {
                named_by != session_id
            });
            self.review_packet_retention_failures
                .retain(|(parent, _, _), _| *parent != session_id);
            // A gone owner releases its runs' settlement-notice hold on
            // history compaction; a pass that already looked selects again.
            if self
                .test_run_registrations
                .values()
                .any(|run| run.settlement_notice_undelivered && run.owning_session_id == session_id)
            {
                self.test_runs.compaction_examined_revision = None;
            }
            self.removed_session_ids.push(session_id);
        }
    }

    /// Restores explicit tombstones drained into a failed persist delta.
    ///
    /// Hidden-session deletes are synthesized from still-hidden records on each
    /// collection pass, so they must not be restored into this explicit queue.
    pub(crate) fn restore_drained_explicit_tombstones(&mut self, session_ids: &[String]) {
        let mut known_removed_ids: HashSet<&str> = self
            .removed_session_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut restored_session_ids = Vec::new();
        for session_id in session_ids {
            if known_removed_ids.insert(session_id.as_str()) {
                restored_session_ids.push(session_id.clone());
            }
        }
        drop(known_removed_ids);
        self.removed_session_ids.extend(restored_session_ids);
    }

    /// Inserts a new session record, stamping it so the persist thread
    /// picks it up on its next tick. Returns the index at which the
    /// record was inserted (end of the `sessions` vec).
    pub(crate) fn push_session(&mut self, mut record: SessionRecord) -> usize {
        if record.is_local_session() {
            self.note_workspace_watch_root(FsPath::new(&record.session.workdir));
        }
        let stamp = self.next_mutation_stamp();
        if record.prompt_history_mutation_stamp == 0 && !record.session.prompt_history.is_empty() {
            record.prompt_history_mutation_stamp = stamp;
        }
        let is_hidden = record.hidden;
        let session_id = record.session.id.clone();
        self.sessions.push(record);
        let index = self.sessions.len() - 1;
        self.session_id_index
            .lock()
            .expect("session id index poisoned")
            .observe_push(&self.sessions, session_id, index);
        if is_hidden {
            self.hidden_retention_dirty = true;
        }
        self.set_session_mutation_stamp_at_index(index, stamp);
        index
    }

    /// Removes the session at `index`, recording its id in
    /// `removed_session_ids` so the persist thread issues a `DELETE`
    /// on its next tick. Panics on out-of-bounds access like the
    /// underlying `Vec::remove` it wraps.
    /// Returns `None` when source tracking defers removal; the original session
    /// and affected subtree remain visible for explicit tracking recovery.
    pub(crate) fn remove_session_at(&mut self, index: usize) -> Option<SessionRecord> {
        let session_id = self.sessions[index].session.id.clone();
        if self.defer_source_observation_removal(&session_id) {
            return None;
        }
        let record = self.sessions.remove(index);
        self.wait_behind_predecessor_wakes
            .retain(|_, target| target.session_id != record.session.id);
        self.pending_wait_withdrawal_barriers
            .remove(&record.session.id);
        self.failed_wait_withdrawal_predecessors
            .remove(&record.session.id);
        self.deferred_failed_withdrawal_prunes.retain(|_, entries| {
            entries.retain(|(sid, _)| sid != &record.session.id);
            !entries.is_empty()
        });
        self.wait_predecessor_dependencies
            .retain(|(sid, _), _| sid != &record.session.id);
        for id in record.wait_prompt_ids.iter() {
            if let Some(resume) = record
                .prompt_deliveries
                .get(id)
                .and_then(|d| d.wait_resume.as_ref())
            {
                crate::prompt_queue::wait_delivery::release_marker(self, &resume.key, id);
            }
        }
        self.session_id_index
            .lock()
            .expect("session id index poisoned")
            .observe_remove_at(&self.sessions, &record.session.id, index);
        self.retain_named_root_sighting_settlements(
            record
                .engram
                .settled_named_root_continuations
                .iter()
                .cloned(),
        );
        // Its outstanding Claude work outlives it, in the same section.
        self.orphan_claude_work(&record.session.id, &record.claude_outstanding);
        EngramHost::reconcile_orphaned_claude_work(self, &record.session.id);
        let id = record.session.id.clone();
        self.record_removed_session(id);
        Some(record)
    }

    /// Keep a consumed settlement with its live root when an adopting
    /// session is removed. The original naming session keeps the receipt
    /// until the root is retired, including across a restart.
    fn retain_named_root_sighting_settlements(
        &mut self,
        keys: impl IntoIterator<Item = EngramNamedRootSettledKey>,
    ) {
        for key in keys {
            let Some(index) = self
                .engram_work_source_roots
                .iter()
                .find(|root| {
                    root.store == key.store
                        && root.claim_id == key.claim_id
                        && root.generation == key.generation
                })
                .and_then(|root| self.find_session_index(&root.named_by_session))
            else {
                continue;
            };
            self.stamp_session_at_index(index);
            record_settled_named_root_continuation(
                &mut self.sessions[index].engram.settled_named_root_continuations,
                &self.engram_work_source_roots,
                key,
            );
        }
    }

    /// `Vec::retain`-style filter that records every dropped session id
    /// as a tombstone. The predicate is called once per record.
    /// Requested removals with unfinished source tracking keep their affected
    /// subtree visible for recovery and create no tombstones for those rows.
    pub(crate) fn retain_sessions<F>(&mut self, mut keep: F)
    where
        F: FnMut(&SessionRecord) -> bool,
    {
        let requested: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|record| (!keep(record)).then(|| record.session.id.clone()))
            .collect();
        if requested.is_empty() {
            return;
        }
        let mut deferred = Vec::new();
        for session_id in &requested {
            if self.defer_source_observation_removal(session_id) {
                deferred.extend(source_observation_removal_set(self, session_id));
            }
        }
        let mut removed_ids: Vec<String> = Vec::new();
        let mut orphaned: Vec<(String, ClaudeOutstandingWork)> = Vec::new();
        let mut settled_sightings = Vec::new();
        self.sessions.retain(|record| {
            let retained =
                !requested.contains(&record.session.id) || deferred.contains(&record.session.id);
            if !retained {
                removed_ids.push(record.session.id.clone());
                settled_sightings.extend(
                    record
                        .engram
                        .settled_named_root_continuations
                        .iter()
                        .cloned(),
                );
                if record.claude_outstanding.any() {
                    orphaned.push((record.session.id.clone(), record.claude_outstanding.clone()));
                }
            }
            retained
        });
        if removed_ids.is_empty() {
            return;
        }
        #[cfg(test)]
        TEST_RETAIN_SESSIONS_INDEX_REBUILDS.with(|count| count.set(count.get() + 1));
        self.session_id_index
            .lock()
            .expect("session id index poisoned")
            .rebuild(&self.sessions);
        self.retain_named_root_sighting_settlements(settled_sightings);
        // Their outstanding Claude work outlives them, in the same section.
        for (session_id, work) in &orphaned {
            self.orphan_claude_work(session_id, work);
            EngramHost::reconcile_orphaned_claude_work(self, session_id);
        }
        for id in removed_ids {
            self.record_removed_session(id);
        }
    }

    /// Selects the subset of state that advanced past `watermark`.
    ///
    /// Called by the background persist thread while it briefly holds
    /// `AppState::inner`. Clones only:
    ///
    /// - App metadata (non-session fields; shallow clones, no transcripts).
    /// - Ids and prompt-history flags for sessions whose
    ///   `mutation_stamp > watermark`. Hidden internal records produce
    ///   `DELETE`s instead of candidates. A visible session that becomes hidden
    ///   must disappear from SQLite rather than leave a stale user-facing row.
    /// - The tombstone list of explicitly removed session ids, drained
    ///   from `removed_session_ids`.
    /// - Delegation ids and delegation tombstones whose runtime-only mutation
    ///   stamps advanced past the watermark.
    ///
    /// Returns a plan carrying the new watermark (`last_mutation_stamp` at
    /// selection time). Large session and delegation values are materialized
    /// separately so a dirty batch cannot monopolize the global mutex.
    ///
    /// Tests also use this selection boundary directly to verify that
    /// concurrent mutations are deferred rather than mixed across revisions.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn collect_persist_delta_plan(&mut self, watermark: u64) -> PersistDeltaPlan {
        let mut changed_sessions = Vec::new();
        let complete = self.delegation_inventory_complete();
        let retry_removed_ids = if complete {
            std::mem::take(&mut self.removed_session_ids)
        } else {
            Vec::new()
        };
        let retry_removed_delegation_ids = if complete {
            std::mem::take(&mut self.removed_delegation_ids)
        } else {
            BTreeMap::new()
        };
        let mut removed_ids = retry_removed_ids.clone();
        let lower_bound = watermark.saturating_add(1);
        if complete {
            let mut needs_hidden_retention = self.hidden_retention_dirty;
            if !needs_hidden_retention && self.last_mutation_stamp > watermark {
                let mut stale_sessions = Vec::new();
                for (stamp, session_id) in self
                    .session_stamps_by_stamp
                    .range((lower_bound, String::new())..)
                {
                    if let Some(index) = self.indexed_session(session_id) {
                        let record = &self.sessions[index];
                        if record.mutation_stamp > watermark
                            && (record.hidden
                                || ((crate::engram::source::runtime_observation_has_removal_duty(
                                    record,
                                ) || record.engram.source_root_bind_owner.is_some())
                                    && self.has_hidden_ancestor(&record.session.id)))
                        {
                            needs_hidden_retention = true;
                            break;
                        }
                    } else {
                        stale_sessions.push((*stamp, session_id.clone()));
                    }
                }
                for (stamp, session_id) in stale_sessions {
                    self.session_stamps_by_stamp
                        .remove(&(stamp, session_id.clone()));
                    if self.session_mutation_stamps.get(&session_id).copied() == Some(stamp) {
                        self.session_mutation_stamps.remove(&session_id);
                    }
                }
            }
            if !needs_hidden_retention && self.last_mutation_stamp > watermark {
                for (_, delegation_id) in self
                    .delegation_stamps_by_stamp
                    .range((lower_bound, String::new())..)
                {
                    let Some(index) = self.indexed_delegation(delegation_id) else {
                        continue;
                    };
                    let parent_id = &self.delegations[index].parent_session_id;
                    if self
                        .indexed_session(parent_id)
                        .is_some_and(|parent_index| self.sessions[parent_index].hidden)
                        || self.has_hidden_ancestor(parent_id)
                    {
                        needs_hidden_retention = true;
                        break;
                    }
                }
            }
            if needs_hidden_retention {
                #[cfg(test)]
                record_persist_delta_plan_stat(|stats| stats.hidden_retention_passes += 1);
                self.retain_hidden_source_observation_sessions();
            }
        }
        if self.last_mutation_stamp > watermark {
            let mut changed_session_entries = Vec::new();
            let mut stale_sessions = Vec::new();
            for (stamp, session_id) in self
                .session_stamps_by_stamp
                .range((lower_bound, String::new())..)
            {
                #[cfg(test)]
                record_persist_delta_plan_stat(|stats| stats.session_scans += 1);
                let Some(index) = self.indexed_session(session_id) else {
                    stale_sessions.push((*stamp, session_id.clone()));
                    continue;
                };
                let record = &self.sessions[index];
                if record.mutation_stamp <= watermark {
                    continue;
                }
                if record.hidden && complete {
                    // A session that changed and is now hidden must not
                    // stay in SQLite, so ensure any prior visible row is
                    // removed.
                    removed_ids.push(record.session.id.clone());
                } else {
                    changed_session_entries.push((
                        index,
                        PersistSessionCandidate {
                            session_id: record.session.id.clone(),
                            mutation_stamp: record.mutation_stamp,
                            persist_prompt_history: record.prompt_history_mutation_stamp
                                > watermark,
                        },
                    ));
                }
            }
            changed_session_entries.sort_unstable_by_key(|(index, _)| *index);
            changed_sessions.extend(
                changed_session_entries
                    .into_iter()
                    .map(|(_, candidate)| candidate),
            );
            for (stamp, session_id) in stale_sessions {
                self.session_stamps_by_stamp
                    .remove(&(stamp, session_id.clone()));
                if self.session_mutation_stamps.get(&session_id).copied() == Some(stamp) {
                    self.session_mutation_stamps.remove(&session_id);
                }
            }
        }
        let changed_delegations = if complete && self.last_mutation_stamp > watermark {
            let mut changed_delegation_entries = self
                .delegation_stamps_by_stamp
                .range((lower_bound, String::new())..)
                .filter_map(|(mutation_stamp, delegation_id)| {
                    #[cfg(test)]
                    record_persist_delta_plan_stat(|stats| stats.delegation_scans += 1);
                    self.indexed_delegation(delegation_id).map(|index| {
                        (
                            index,
                            PersistDelegationCandidate {
                                delegation_id: delegation_id.clone(),
                                mutation_stamp: *mutation_stamp,
                            },
                        )
                    })
                })
                .collect::<Vec<_>>();
            changed_delegation_entries.sort_unstable_by_key(|(index, _)| *index);
            changed_delegation_entries
                .into_iter()
                .map(|(_, candidate)| candidate)
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let removed_delegation_ids = retry_removed_delegation_ids
            .iter()
            .filter_map(|(delegation_id, stamp)| {
                (*stamp > watermark).then(|| delegation_id.clone())
            })
            .collect::<Vec<_>>();

        PersistDeltaPlan {
            metadata: PersistedState::metadata_delta_from_inner(self),
            changed_sessions,
            removed_session_ids: removed_ids,
            changed_delegations,
            removed_delegation_ids,
            drained_delegation_tombstones: retry_removed_delegation_ids,
            drained_explicit_tombstones: retry_removed_ids,
            watermark: self.last_mutation_stamp,
        }
    }

    /// Materializes a persist plan against this state value.
    ///
    /// Tests and synchronous helpers use this form directly. The production
    /// worker uses [`collect_persist_delta_from_shared_state`] so it can release
    /// the global mutex between individual record snapshots.
    #[cfg(test)]
    pub(crate) fn materialize_persist_delta(&self, plan: PersistDeltaPlan) -> PersistDelta {
        materialize_persist_delta_plan(
            plan,
            |candidate| {
                let Some(record) = self
                    .indexed_session(&candidate.session_id)
                    .map(|index| &self.sessions[index])
                else {
                    return PersistCandidateMaterialization::Changed;
                };
                if record.hidden || record.mutation_stamp != candidate.mutation_stamp {
                    return PersistCandidateMaterialization::Changed;
                }
                let mut persisted = PersistedSessionRecord::from_record(record);
                persisted.persist_prompt_history = candidate.persist_prompt_history;
                PersistCandidateMaterialization::Snapshot(persisted)
            },
            |candidate| {
                let Some(delegation) = self
                    .indexed_delegation(&candidate.delegation_id)
                    .map(|index| &self.delegations[index])
                else {
                    return PersistCandidateMaterialization::Changed;
                };
                if self
                    .delegation_mutation_stamps
                    .get(&candidate.delegation_id)
                    .copied()
                    != Some(candidate.mutation_stamp)
                {
                    return PersistCandidateMaterialization::Changed;
                }
                PersistCandidateMaterialization::Snapshot(delegation.clone())
            },
        )
    }

    /// Collects and materializes one delta without an external state mutex.
    ///
    /// This remains the convenient test/synchronous surface. Production must
    /// call [`collect_persist_delta_from_shared_state`] to avoid one cumulative
    /// lock hold across all large records.
    #[cfg(test)]
    pub(crate) fn collect_persist_delta(&mut self, watermark: u64) -> PersistDelta {
        let plan = self.collect_persist_delta_plan(watermark);
        self.materialize_persist_delta(plan)
    }

    #[cfg(test)]
    pub(crate) fn trim_persisted_session_tails(
        &mut self,
        watermark: u64,
        persisted_session_ids: &[String],
    ) {
        for session_id in persisted_session_ids {
            drop(self.trim_persisted_session_tail(watermark, session_id));
        }
        drop(self.trim_cold_transcript_candidates(watermark));
    }

    fn trim_persisted_session_tail(
        &mut self,
        watermark: u64,
        session_id: &str,
    ) -> Option<(MessageSequence, HashMap<String, usize>)> {
        let index = self.indexed_session(session_id)?;
        let record = &self.sessions[index];
        if record.mutation_stamp > watermark
            || matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
        {
            return None;
        }
        // A finished delegation child keeps nothing resident once its
        // transcript is durable; it is read from SQLite on demand.
        let limit = self.cold_trim_limit(index);
        detach_retained_session_messages(&mut self.sessions[index], limit)
    }

    /// Returns whether `session_id` has any hidden ancestor in the delegation
    /// graph, walking only incoming child->parent links in O(depth).
    pub(crate) fn has_hidden_ancestor(&self, session_id: &str) -> bool {
        let mut visited = HashSet::new();
        let mut frontier = vec![session_id.to_owned()];
        visited.insert(session_id.to_owned());
        while let Some(current) = frontier.pop() {
            let as_child = self.indexed_child_delegations_for_session(&current);
            for position in as_child {
                let parent_id = &self.delegations[position].parent_session_id;
                if !visited.insert(parent_id.clone()) {
                    continue;
                }
                if self
                    .indexed_session(parent_id)
                    .is_some_and(|index| self.sessions[index].hidden)
                {
                    return true;
                }
                frontier.push(parent_id.clone());
            }
        }
        false
    }

    /// Keyed O(1) lookup of any session (including hidden/internal records)
    /// by TermAl session id, synced to `sessions`'s structural stamp.
    pub(crate) fn indexed_session(&self, session_id: &str) -> Option<usize> {
        self.session_id_index
            .lock()
            .expect("session id index poisoned")
            .lookup(&self.sessions, session_id)
    }

    /// Keyed O(1) lookup of a visible (non-hidden) session by TermAl session id.
    pub(crate) fn indexed_visible_session(&self, session_id: &str) -> Option<usize> {
        let index = self.indexed_session(session_id)?;
        (!self.sessions[index].hidden).then_some(index)
    }

    /// Returns the index of any session, including internal records, by
    /// TermAl session id. User-facing queries should use
    /// [`StateInner::find_visible_session_index`].
    pub(crate) fn find_session_index(&self, session_id: &str) -> Option<usize> {
        #[cfg(test)]
        record_persist_delta_plan_stat(|stats| stats.linear_session_lookups += 1);
        self.sessions
            .iter()
            .position(|record| record.session.id == session_id)
    }

    /// Returns the index of a visible (non-hidden) session by id.
    pub(crate) fn find_visible_session_index(&self, session_id: &str) -> Option<usize> {
        #[cfg(test)]
        record_persist_delta_plan_stat(|stats| stats.linear_session_lookups += 1);
        self.sessions
            .iter()
            .position(|record| !record.hidden && record.session.id == session_id)
    }

    /// Locates a remote-proxy session by its `(remote_id,
    /// remote_session_id)` pair — used by the SSE bridge in
    /// `remote/sync.rs` when replaying events arriving from a
    /// remote.
    pub(crate) fn find_remote_session_index(
        &self,
        remote_id: &str,
        remote_session_id: &str,
    ) -> Option<usize> {
        self.sessions.iter().position(|record| {
            record.remote_id.as_deref() == Some(remote_id)
                && record.remote_session_id.as_deref() == Some(remote_session_id)
        })
    }

    /// Locates a remote-proxy orchestrator instance by its
    /// `(remote_id, remote_orchestrator_instance_id)` pair.
    pub(crate) fn find_remote_orchestrator_index(
        &self,
        remote_id: &str,
        remote_orchestrator_id: &str,
    ) -> Option<usize> {
        self.orchestrator_instances.iter().position(|instance| {
            instance.remote_id.as_deref() == Some(remote_id)
                && instance.remote_orchestrator_id.as_deref() == Some(remote_orchestrator_id)
        })
    }

    /// Returns a reference to the [`Project`] with the given id, or
    /// `None` if not present.
    pub(crate) fn find_project(&self, project_id: &str) -> Option<&Project> {
        self.projects
            .iter()
            .find(|project| project.id == project_id)
    }

    /// Returns a reference to the [`RemoteConfig`] with the given
    /// id, or `None` if not present.
    pub(crate) fn find_remote(&self, remote_id: &str) -> Option<&RemoteConfig> {
        self.preferences
            .remotes
            .iter()
            .find(|remote| remote.id == remote_id)
    }

    /// Returns the deepest-matching local [`Project`] whose
    /// `root_path` is an ancestor of `workdir`, or `None` if no
    /// project owns the path. Used by `create_session` to auto-bind
    /// new sessions to an enclosing project.
    pub(crate) fn find_project_for_workdir(&self, workdir: &str) -> Option<&Project> {
        let target = FsPath::new(workdir);
        self.projects
            .iter()
            .filter(|project| {
                project.remote_id == LOCAL_REMOTE_ID
                    && codex_discovery_scope_contains(&project.root_path, target)
            })
            .max_by_key(|project| project.root_path.len())
    }
}

/// Converts a lightweight persist plan into owned rows.
///
/// A candidate that changes, disappears, or becomes hidden after selection is
/// omitted instead of mixing state from two revisions. A later mutation stamp
/// or an explicit removal tombstone selects that record again without
/// rewriting stable snapshots from this batch.
fn materialize_persist_delta_plan(
    plan: PersistDeltaPlan,
    mut snapshot_session: impl FnMut(
        &PersistSessionCandidate,
    ) -> PersistCandidateMaterialization<PersistedSessionRecord>,
    mut snapshot_delegation: impl FnMut(
        &PersistDelegationCandidate,
    ) -> PersistCandidateMaterialization<DelegationRecord>,
) -> PersistDelta {
    let PersistDeltaPlan {
        metadata,
        changed_sessions: session_candidates,
        removed_session_ids,
        changed_delegations: delegation_candidates,
        removed_delegation_ids,
        drained_delegation_tombstones,
        drained_explicit_tombstones,
        watermark,
    } = plan;

    let mut changed_sessions = Vec::with_capacity(session_candidates.len());
    let mut deferred_session_ids = Vec::new();
    let mut deferred_prompt_history_session_ids = Vec::new();
    for candidate in session_candidates {
        match snapshot_session(&candidate) {
            PersistCandidateMaterialization::Snapshot(record) => changed_sessions.push(record),
            PersistCandidateMaterialization::Changed => {
                if candidate.persist_prompt_history {
                    deferred_prompt_history_session_ids.push(candidate.session_id.clone());
                }
                deferred_session_ids.push(candidate.session_id);
            }
        }
        std::thread::yield_now();
    }

    let mut changed_delegations = Vec::with_capacity(delegation_candidates.len());
    let mut deferred_delegation_ids = Vec::new();
    for candidate in delegation_candidates {
        match snapshot_delegation(&candidate) {
            PersistCandidateMaterialization::Snapshot(record) => changed_delegations.push(record),
            PersistCandidateMaterialization::Changed => {
                deferred_delegation_ids.push(candidate.delegation_id)
            }
        }
        std::thread::yield_now();
    }

    PersistDelta {
        metadata,
        changed_sessions,
        removed_session_ids,
        changed_delegations: (!changed_delegations.is_empty()).then_some(changed_delegations),
        removed_delegation_ids,
        deferred_session_ids,
        deferred_prompt_history_session_ids,
        deferred_delegation_ids,
        drained_delegation_tombstones,
        drained_explicit_tombstones,
        watermark,
    }
}

/// Applies a later materialization pass over an earlier one.
///
/// The later pass is authoritative for any repeated id. A newer snapshot
/// cancels an earlier delete, while a newer delete removes an earlier
/// snapshot. Session prompt-history persistence is cumulative across the two
/// passes so replacing an older row snapshot cannot lose a history write that
/// was selected by the first watermark.
pub(crate) fn merge_persist_delta_passes(
    mut earlier: PersistDelta,
    later: PersistDelta,
) -> PersistDelta {
    let PersistDelta {
        metadata,
        changed_sessions: later_changed_sessions,
        removed_session_ids: later_removed_session_ids,
        changed_delegations: later_changed_delegations,
        removed_delegation_ids: later_removed_delegation_ids,
        deferred_session_ids,
        deferred_prompt_history_session_ids,
        deferred_delegation_ids,
        drained_delegation_tombstones,
        drained_explicit_tombstones,
        watermark,
    } = later;

    for session_id in later_removed_session_ids {
        earlier
            .changed_sessions
            .retain(|record| record.session.id != session_id);
        if !earlier.removed_session_ids.contains(&session_id) {
            earlier.removed_session_ids.push(session_id);
        }
    }
    for mut record in later_changed_sessions {
        let session_id = record.session.id.clone();
        earlier
            .removed_session_ids
            .retain(|removed_id| removed_id != &session_id);
        if let Some(existing) = earlier
            .changed_sessions
            .iter_mut()
            .find(|existing| existing.session.id == session_id)
        {
            record.persist_prompt_history |= existing.persist_prompt_history;
            *existing = record;
        } else {
            earlier.changed_sessions.push(record);
        }
    }

    let mut changed_delegations = earlier.changed_delegations.take().unwrap_or_default();
    for delegation_id in later_removed_delegation_ids {
        changed_delegations.retain(|delegation| delegation.id != delegation_id);
        if !earlier.removed_delegation_ids.contains(&delegation_id) {
            earlier.removed_delegation_ids.push(delegation_id);
        }
    }
    for delegation in later_changed_delegations.unwrap_or_default() {
        earlier
            .removed_delegation_ids
            .retain(|removed_id| removed_id != &delegation.id);
        if let Some(existing) = changed_delegations
            .iter_mut()
            .find(|existing| existing.id == delegation.id)
        {
            *existing = delegation;
        } else {
            changed_delegations.push(delegation);
        }
    }
    earlier.changed_delegations = (!changed_delegations.is_empty()).then_some(changed_delegations);

    for session_id in drained_explicit_tombstones {
        if !earlier.drained_explicit_tombstones.contains(&session_id) {
            earlier.drained_explicit_tombstones.push(session_id);
        }
    }
    for (delegation_id, stamp) in drained_delegation_tombstones {
        earlier
            .drained_delegation_tombstones
            .entry(delegation_id)
            .and_modify(|existing| *existing = (*existing).max(stamp))
            .or_insert(stamp);
    }

    earlier.metadata = metadata;
    earlier.deferred_session_ids = deferred_session_ids;
    earlier.deferred_prompt_history_session_ids = deferred_prompt_history_session_ids;
    earlier.deferred_delegation_ids = deferred_delegation_ids;
    earlier.watermark = watermark;
    earlier
}

/// Rechecks and trims one committed tail per state acquisition. The retired
/// pointer storage and any last message bodies are destroyed after release.
/// The writer owns watermark advancement and fence acknowledgement separately.
#[track_caller]
pub(crate) fn trim_persisted_session_tails_from_shared_state(
    inner: &StateMutex<StateInner>,
    watermark: u64,
    persisted_session_ids: &[String],
) {
    if persisted_session_ids.is_empty() {
        return;
    }
    for session_id in persisted_session_ids {
        let retired = {
            let mut state = inner.lock().expect("state mutex poisoned");
            state.trim_persisted_session_tail(watermark, session_id)
        };
        #[cfg(test)]
        observe_persist_tail_trim_boundary(session_id, "before_disposal");
        drop(retired);
        #[cfg(test)]
        observe_persist_tail_trim_boundary(session_id, "unit_complete");
    }
}

/// After every committed persistence pass, including one that wrote no
/// session rows: finished children that a transient blocker or a pin kept
/// resident get their trim here. Their bodies are dropped after release.
/// Returns when a candidate's file-change grace window ends, the moment a
/// pass must recheck it even if nothing else is written by then.
pub(crate) fn trim_cold_transcript_candidates_from_shared_state(
    inner: &StateMutex<StateInner>,
    watermark: u64,
) -> Option<std::time::Instant> {
    let (retired, recheck_at) = {
        let mut state = inner.lock().expect("state mutex poisoned");
        // One clock sample: a window the trim saw open is the one rearmed.
        let now = std::time::Instant::now();
        let retired = state.trim_cold_transcript_candidates_at(watermark, now);
        (retired, state.cold_transcript_grace_recheck_at(now))
    };
    drop(retired);
    recheck_at
}

#[cfg(test)]
thread_local! {
    pub(crate) static PERSIST_TAIL_TRIM_BOUNDARY: std::cell::RefCell<Option<Box<dyn FnMut(&str, &'static str)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn observe_persist_tail_trim_boundary(session_id: &str, phase: &'static str) {
    PERSIST_TAIL_TRIM_BOUNDARY.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(session_id, phase);
        }
    });
}

/// Builds a persistence delta without holding the global mutex across the
/// whole dirty batch.
///
/// The first acquisition captures only metadata, ids, flags, tombstones, and
/// the target watermark. Each large session/delegation snapshot gets its own
/// acquisition, allowing unrelated state work to run between records.
#[cfg(test)]
pub(crate) fn collect_persist_delta_from_shared_state(
    inner: &StateMutex<StateInner>,
    watermark: u64,
) -> PersistDelta {
    collect_persist_delta_from_shared_state_with_prompt_history_carry(
        inner,
        watermark,
        &BTreeSet::new(),
    )
}

pub(crate) fn record_persisted_gemini_conversations(
    inner: &StateMutex<StateInner>,
    delta: &PersistDelta,
    persisted_session_ids: &[String],
) {
    if delta.changed_sessions.is_empty()
        || persisted_session_ids.is_empty()
        || !delta
            .changed_sessions
            .iter()
            .any(|captured| captured.gemini_conversation.is_some())
    {
        return;
    }
    let committed = persisted_session_ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    let mut gemini_updates = HashMap::new();
    for captured in &delta.changed_sessions {
        if captured.gemini_conversation.is_some()
            && committed.contains(captured.session.id.as_str())
        {
            gemini_updates.insert(captured.session.id.as_str(), captured);
        }
    }
    if gemini_updates.is_empty() {
        return;
    }
    let mut state = inner.lock().expect("state mutex poisoned");
    for (session_id, captured) in gemini_updates {
        let Some(index) = state.indexed_session(session_id) else {
            continue;
        };
        state.sessions[index].record_durable_gemini_conversation(
            captured.captured_gemini_generation,
            captured.external_session_id.clone(),
            captured.gemini_conversation.clone(),
        );
    }
}

/// Reuse the session mutation owner for rejected rows. The successful global
/// watermark may advance, but neither their bodies nor prompt history was saved.
pub(crate) fn retain_unpersisted_session_changes(
    inner: &StateMutex<StateInner>,
    delta: &PersistDelta,
    persisted_session_ids: &[String],
) {
    let committed = persisted_session_ids
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    for captured in &delta.changed_sessions {
        if committed.contains(captured.session.id.as_str()) {
            continue;
        }
        let mut state = inner.lock().expect("state mutex poisoned");
        let Some(index) = state.indexed_session(&captured.session.id) else {
            continue;
        };
        if state.sessions[index].hidden {
            continue;
        }
        // A closing job in the refused row never reaches the store, so the
        // closing read that starts from the saved job cannot run: the next
        // opening must not wait for it.
        mark_closing_focus_row_refused(
            &mut state.sessions[index].engram,
            &captured.engram_unadmitted_closing_jobs,
        );
        if state.sessions[index].mutation_stamp <= delta.watermark {
            // No successor change is overwritten, and no rejected content is
            // installed. Only the existing dirty-row selection clock advances.
            let _ = state.session_mut_by_index(index);
        }
        if captured.persist_prompt_history {
            let record = &mut state.sessions[index];
            record.prompt_history_mutation_stamp = record.mutation_stamp;
        }
    }
}

pub(crate) fn collect_persist_delta_from_shared_state_with_prompt_history_carry(
    inner: &StateMutex<StateInner>,
    watermark: u64,
    prompt_history_carry: &BTreeSet<String>,
) -> PersistDelta {
    collect_persist_delta_from_shared_state_with_carry_and_first_plan_hook(
        inner,
        watermark,
        prompt_history_carry,
        || {},
    )
}

#[cfg(test)]
pub(crate) fn collect_persist_delta_from_shared_state_with_first_plan_hook(
    inner: &StateMutex<StateInner>,
    watermark: u64,
    after_first_plan: impl FnOnce(),
) -> PersistDelta {
    collect_persist_delta_from_shared_state_with_carry_and_first_plan_hook(
        inner,
        watermark,
        &BTreeSet::new(),
        after_first_plan,
    )
}

pub(crate) fn collect_persist_delta_from_shared_state_with_carry_and_first_plan_hook(
    inner: &StateMutex<StateInner>,
    watermark: u64,
    prompt_history_carry: &BTreeSet<String>,
    after_first_plan: impl FnOnce(),
) -> PersistDelta {
    let first = collect_persist_delta_pass_from_shared_state(
        inner,
        watermark,
        prompt_history_carry,
        after_first_plan,
    );
    if first.deferred_session_ids.is_empty() && first.deferred_delegation_ids.is_empty() {
        return first;
    }

    // A single bounded re-plan closes the common race where one mutation lands
    // between selection and that record's snapshot lock, without turning a hot
    // session into an unbounded in-tick loop. The second pass starts at the
    // first plan's watermark, so already-stable rows are not selected again.
    let mut retry_prompt_history_carry = prompt_history_carry.clone();
    retry_prompt_history_carry.extend(first.deferred_prompt_history_session_ids.iter().cloned());
    let retry = collect_persist_delta_pass_from_shared_state(
        inner,
        first.watermark,
        &retry_prompt_history_carry,
        || {},
    );
    let merged = merge_persist_delta_passes(first, retry);
    if !merged.deferred_session_ids.is_empty() || !merged.deferred_delegation_ids.is_empty() {
        eprintln!(
            "[termal] persist snapshot still deferred after bounded retry: {} session(s), {} delegation(s)",
            merged.deferred_session_ids.len(),
            merged.deferred_delegation_ids.len(),
        );
    }
    merged
}

pub(crate) fn collect_persist_delta_pass_from_shared_state(
    inner: &StateMutex<StateInner>,
    watermark: u64,
    prompt_history_carry: &BTreeSet<String>,
    after_plan: impl FnOnce(),
) -> PersistDelta {
    let mut plan =
        persist_collect_locked(inner, |state| state.collect_persist_delta_plan(watermark));
    for candidate in &mut plan.changed_sessions {
        candidate.persist_prompt_history |= prompt_history_carry.contains(&candidate.session_id);
    }
    after_plan();

    materialize_persist_delta_plan(
        plan,
        |candidate| {
            persist_collect_locked(inner, |state| {
                let Some(index) = state.indexed_session(&candidate.session_id) else {
                    return PersistCandidateMaterialization::Changed;
                };
                if state.sessions[index].hidden
                    || state.sessions[index].mutation_stamp != candidate.mutation_stamp
                {
                    return PersistCandidateMaterialization::Changed;
                }
                let retention =
                    engram_plan_terminal_closing_job_eviction(&state.sessions[index].engram);
                if retention.has_evictions() {
                    retention.apply(&mut state.sessions[index].engram);
                }
                let closing_jobs = state.sessions[index].engram.unadmitted_closing_jobs.clone();
                let mut persisted = PersistedSessionRecord::from_record_with_closing_jobs(
                    &state.sessions[index],
                    closing_jobs,
                );
                persisted.persist_prompt_history = candidate.persist_prompt_history;
                PersistCandidateMaterialization::Snapshot(persisted)
            })
        },
        |candidate| {
            persist_collect_locked(inner, |state| {
                let Some(delegation) = state
                    .indexed_delegation(&candidate.delegation_id)
                    .map(|index| &state.delegations[index])
                else {
                    return PersistCandidateMaterialization::Changed;
                };
                if state
                    .delegation_mutation_stamps
                    .get(&candidate.delegation_id)
                    .copied()
                    != Some(candidate.mutation_stamp)
                {
                    return PersistCandidateMaterialization::Changed;
                }
                PersistCandidateMaterialization::Snapshot(delegation.clone())
            })
        },
    )
}

fn delegation_id_from_child_session_marker(record: &SessionRecord) -> Option<String> {
    record
        .session
        .messages
        .first()
        .and_then(|message| delegation_id_from_message_marker(message, &record.session.id))
}

fn delegation_id_from_message_marker(
    message: &Message,
    expected_child_session_id: &str,
) -> Option<String> {
    match message {
        Message::Text {
            author: Author::You,
            text,
            ..
        } => delegation_id_from_delegated_child_marker(text, expected_child_session_id),
        _ => None,
    }
}

pub(crate) fn delegation_id_from_delegated_child_marker(
    text: &str,
    expected_child_session_id: &str,
) -> Option<String> {
    let (delegation_id, child_session_id) = delegated_child_marker_parts(text)?;
    (child_session_id == expected_child_session_id).then(|| delegation_id.to_owned())
}

/// Parses the identity-bearing fields from the reserved delegation bootstrap
/// prefix once. Callers that only need classification can test this helper,
/// while durable parent-link repair additionally compares the child id.
fn delegated_child_marker_parts(text: &str) -> Option<(&str, &str)> {
    // This mirrors `build_delegation_prompt`: the marker must be the leading
    // prompt text and both identity fields must use the reserved shape. The
    // caller that repairs a durable parent link additionally checks that the
    // parsed child id matches the session being repaired.
    let after_marker = text
        .trim_start()
        .strip_prefix(DELEGATED_CHILD_SESSION_MARKER)?;
    let after_opening_tick = after_marker.strip_prefix(" `")?;
    let closing_tick = after_opening_tick.find('`')?;
    let after_closing_tick = &after_opening_tick[closing_tick + 1..];
    if !after_closing_tick.starts_with(".\n") && !after_closing_tick.starts_with(".\r\n") {
        return None;
    }
    let delegation_id = normalize_optional_identifier(Some(&after_opening_tick[..closing_tick]))?;
    if !is_valid_delegation_marker_id(delegation_id) {
        return None;
    }
    let child_session_id = child_session_id_from_delegated_child_marker(text)?;
    Some((delegation_id, child_session_id))
}

pub(crate) fn is_delegated_child_bootstrap_title(text: &str) -> bool {
    delegated_child_marker_parts(text).is_some()
}

fn child_session_id_from_delegated_child_marker(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let after_label = line.strip_prefix("Child session:")?;
        let after_opening_tick = after_label.strip_prefix(" `")?;
        let closing_tick = after_opening_tick.find('`')?;
        let after_closing_tick = &after_opening_tick[closing_tick + 1..];
        after_closing_tick
            .is_empty()
            .then_some(&after_opening_tick[..closing_tick])
    })
}

fn is_valid_delegation_marker_id(delegation_id: &str) -> bool {
    let Some(suffix) = delegation_id.strip_prefix("delegation-") else {
        return false;
    };
    !suffix.is_empty()
        && suffix
            .chars()
            .all(|candidate| candidate.is_ascii_alphanumeric() || candidate == '-')
}
