/*
Backend regression tests
Coverage is organized around production seams rather than tiny private helpers:
  - HTTP router behavior
  - state mutation and persistence
  - runtime protocol normalization
  - remote/orchestrator integration helpers
The local fixtures below keep tests close to real wiring so include!-based
refactors still exercise the same cross-file behavior the app depends on.
*/

use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use phase_sync::receive_result as recv_within_guard;
use tower::util::ServiceExt;

mod fixture_timings;
use fixture_timings::{FixtureTimings, fixture_phase, timed_fixture_state_mutex};

mod workspace_pending_memory;

mod acceptance_evaluation;
mod acceptance_settings;
mod acp_gemini;
mod acp_permission_modes;
mod acp_tool_status;
mod agent_commands;
mod agent_readiness;
mod bounded_read_cleanup;
mod bounded_read_cleanup_budget;
mod bounded_read_process;
mod bounded_read_reader_start;
mod bounded_read_retained;
mod claude;
mod claude_compact_hook;
mod claude_frame_router;
mod claude_native_denial;
mod claude_permission_boundary;
mod claude_refusal_signal;
mod claude_turn_ownership;
mod cli;
mod codex_bin;
mod codex_delegation_process_tree;
mod codex_delegation_release;
mod codex_delegation_release_restart;
mod codex_discovery;
mod codex_home;
mod codex_profile_routing;
mod codex_protocol;
mod codex_read_guidance;
mod codex_read_only_profile;
mod codex_read_only_tracker;
mod codex_reviewer_mcp_startup;
mod codex_root_mcp_approvals;
mod codex_sandbox_approvals;
mod commit_hidden_retain_cost;
mod output_encoding_routes;
pub(crate) use codex_reviewer_mcp_startup::run_settlement_gap_hook;
mod capture_lifetime;
mod capture_shutdown_regressions;
mod codex_terminal_reset;
mod codex_thread_recovery;
mod codex_thread_reload;
mod codex_threads;
mod codex_token_usage;
mod conversation_markers;
mod coordination_board_routes;
mod coordination_instructions;
mod crash_restart_drill;
mod cursor;
mod delegation_child_links;
mod delegation_cold_history;
mod delegation_followup_admission;
mod delegation_lifecycle;
mod delegation_metadata;
mod delegation_outcome_recovery;
mod delegation_persistence;
#[cfg(windows)]
mod delegation_process_cleanup;
mod delegation_read_only;
mod delegation_refresh_cut;
mod delegation_result_parser;
mod delegation_review_access;
mod delegation_review_attempts;
mod delegation_review_results;
mod delegation_startup_budget;
mod delegation_support;
mod delegation_validation;
mod delegation_wait;
mod delegation_worker;
mod delegation_worker_handoff;
mod delegation_worktree_location;
mod delegation_worktree_owner;
mod delegations;
mod drop_poisoned_mutex;
mod session_restart_recovery;
mod session_role_discovery_and_injection;
mod source_capture;
// Also mounts initial_state_snapshot.rs and state_diff_broadcast.rs, sharing
// the snapshot-cache fixtures.
mod deferred_state_snapshot;
mod engram_authority_fence_phases;
mod engram_authority_fixture;
mod engram_batch_binds;
mod engram_budget_clock_boundary;
mod engram_budget_watchdog_unwind;
mod engram_child_temp;
pub(crate) use engram_child_temp::link_directory as fixture_link_directory;
mod engram_claude_hazards_index;
mod engram_claude_resume;
mod engram_compaction;
mod engram_gemini_resume;
mod engram_host_adapter;
mod engram_import_hold_decision;
mod engram_import_reconciliation;
mod engram_readiness;
mod engram_readiness_test_seam;
mod engram_recovery_format;
mod engram_recovery_validation;
mod engram_retired_authority_settlement;
mod engram_retry_hold_projection;
// The source-root naming tests (engram_source_root_naming.rs) are mounted
// under engram_host_adapter's turn_observations module, whose ClaimedRoot
// fixture they share.
mod engram_source_roots;

fn launcher_source_id_fixture() -> Value {
    json!({"commit":"a".repeat(40),"tree":"b".repeat(40),"submodules":[],"changes":[]})
}

fn launcher_git_delta_id_fixture() -> Value {
    json!({
        "commit": "a".repeat(40),
        "tree": "b".repeat(40),
        "git_delta": {"sha256": "c".repeat(64), "dirty": false, "gitlinks": []}
    })
}
mod engram_declared_source_fixture;
mod engram_source_command;
mod engram_source_id;
mod engram_source_id_capture;
mod engram_source_id_live;
mod engram_source_owner;
mod engram_unadmitted_capture_diagnostic;
mod engram_verification_bind;
mod evaluator_tool_access;
mod federation_build_compatibility;
mod federation_build_recovery_availability;
mod federation_build_recovery_races;
mod federation_build_requalification_controls;
mod federation_entrypoints;
mod federation_entrypoints_child;
mod federation_entrypoints_control;
mod federation_entrypoints_fixture;
mod federation_entrypoints_regressions;
mod federation_entrypoints_writer;
mod federation_entrypoints_writer_observer;
mod federation_onboarding;
mod federation_onboarding_atomic;
mod federation_onboarding_boundaries;
mod federation_onboarding_child;
mod federation_onboarding_deadlines;
mod federation_onboarding_external;
mod federation_onboarding_fixture;
#[cfg(windows)]
mod federation_onboarding_image;
mod federation_onboarding_image_controls;
mod federation_onboarding_process;
mod federation_onboarding_record;
mod federation_onboarding_recovery;
mod federation_onboarding_repairs;
mod federation_onboarding_writer;
mod file_changes;
mod git;
mod home_fixture;
mod http_routes;
mod http_write_chunks;
mod instruction_search;
mod json_rpc;
mod kimi;
mod kimi_approvals;
mod kimi_read_only;
mod load_sensitive_limits;
mod mailbox_acknowledged_wake;
mod mailbox_relay_protocol;
mod mailbox_relay_schema;
mod mailbox_relay_store;
mod mailboxes;
mod opencode_approvals;
mod opencode_config;
mod orchestrator;
mod ordered_publication;
pub(crate) mod phase_sync;
mod pinned_git_read;
mod queue_pause_reason;
mod queue_resume_all;
mod read_only_orientation;
mod retired_review_surface;
mod runtime_fixture_processes;
mod test_temp_paths;
mod work_memories;
pub use orchestrator::{
    sample_deadlocked_orchestrator_template_draft, sample_orchestrator_template_draft,
};
mod federation_bootstrap;
mod federation_bounds;
mod federation_control_fixture;
mod federation_credentials;
mod federation_delivery_schema;
mod federation_enrollment;
mod federation_executor_delivery;
mod federation_executor_journal;
mod federation_executor_store;
mod federation_link;
mod federation_link_diagnostics;
mod federation_listener_io;
mod federation_loopback;
mod federation_mailbox_alias_grammar;
mod federation_mailbox_append_atomic;
mod federation_mailbox_authority;
mod federation_mailbox_boundaries;
mod federation_mailbox_child;
mod federation_mailbox_delivery_capability;
mod federation_mailbox_delivery_crash;
mod federation_mailbox_delivery_process;
mod federation_mailbox_delivery_review_r1;
mod federation_mailbox_intent_lifecycle;
mod federation_mailbox_intent_remote;
mod federation_mailbox_intents;
mod federation_mailbox_loopback;
mod federation_mailbox_native_link;
mod federation_mailbox_participation;
mod federation_mailbox_process;
mod federation_mailbox_protocol;
mod federation_mailbox_timeout;
mod federation_mailboxes;
mod federation_native_binding_proof;
mod federation_prompt_policy;
mod federation_registry;
mod federation_rpc;
mod federation_runtime;
mod federation_security;
mod federation_ssh;
mod federation_stdio_bridge;
mod handoffs;
mod host_lifecycle;
mod peer_messages;
mod persist;
mod persist_boot_timings;
mod persist_cold_history;
mod persist_delta;
mod persist_fence;
mod persist_message_delta;
mod persist_observer;
mod project_creation_races;
mod project_digest;
mod project_environment;
mod projects;
mod prompt_delivery;
mod prompt_delivery_codex_write;
mod prompt_target_parity;
mod provider_capacity_retry;
mod queue_delivery_history;
mod queued_prompt_durability;
mod read_only_quoted_separators;
mod read_only_refusal_rules;
mod read_only_sed;
mod remote;
mod remote_authority_races;
mod remote_delta_replay;
mod remote_hydration;
mod remote_native_only_exchange;
mod remote_orchestrator;
mod remote_prompt_journal;
mod remote_prompt_primary;
mod remote_prompt_projection;
mod remote_proxy_rebase_collision;
mod remote_session_workdir;
mod remote_state_events;
mod remote_sync_noop_stamp;
mod remote_terminal;
mod response_board;
mod runtime_rpc;
mod server_instance_lock;
mod session_actions;
mod session_body_sequence;
mod session_history_snapshot;
mod session_lifecycle;
mod session_row_snapshot;
mod session_settings;
mod session_stamp_delta;
mod session_stop;
mod session_stop_idle_wait;
mod session_stop_runtime;
mod session_waits;
mod shared_codex;
mod shared_codex_events;
mod shared_codex_thread_setup;
mod state_lock_registration;
mod state_mutex;
mod telegram;
mod telegram_documents;
mod telegram_forwarding;
mod telegram_missing_sessions;
mod telegram_relay_lifecycle;
mod telegram_settings;
mod telegram_support;
mod terminal;
mod test_child_temp;
mod test_panic_journal;
mod test_run_cards;
mod test_run_waits;
mod test_runs;
mod turns;
mod work_visualizer;
mod workspace;
mod workspace_labels;

#[derive(Default)]
struct TestRecorder {
    native_tool_activities: Vec<(Option<String>, bool)>,
    approvals: Vec<(String, String, String)>,
    codex_approvals: Vec<(String, String, String, CodexPendingApproval)>,
    codex_user_input_requests: Vec<(
        String,
        String,
        Vec<UserInputQuestion>,
        CodexPendingUserInput,
    )>,
    codex_mcp_elicitation_requests: Vec<(
        String,
        String,
        McpElicitationRequestPayload,
        CodexPendingMcpElicitation,
    )>,
    codex_app_requests: Vec<(String, String, String, Value, CodexPendingAppRequest)>,
    commands: Vec<(String, String, CommandStatus)>,
    /// What each runtime handler said about a finished command's end, by key.
    command_exits: Vec<(String, EngramCommandExit)>,
    /// Keys of commands a handler said will never report their end.
    abandoned_commands: Vec<String>,
    /// What each runtime handler said about a started command, by key: the
    /// command line it runs and the directory it runs in.
    command_starts: Vec<(String, Option<String>, Option<String>)>,
    /// What each runtime handler said again about a started command, by key,
    /// without starting or ending it.
    command_descriptions: Vec<(String, Option<String>, Option<String>)>,
    diffs: Vec<(String, String, String, ChangeType)>,
    errors: Vec<String>,
    parallel_agents: Vec<Vec<ParallelAgentProgress>>,
    subagent_results: Vec<(String, String)>,
    thinking: Vec<(String, Vec<String>)>,
    texts: Vec<String>,
    text_deltas: Vec<String>,
    streaming_text_delta_start: Option<usize>,
    streaming_text_active: bool,
    finish_streaming_text_calls: usize,
    reset_turn_state_calls: usize,
}

#[test]
fn format_runtime_stderr_prefix_includes_timestamp_and_label() {
    assert_eq!(
        format_runtime_stderr_prefix("codex", "12:59:03"),
        "codex stderr [12:59:03]>"
    );
    assert_eq!(
        format_runtime_stderr_prefix("gemini", "12:59:04"),
        "gemini stderr [12:59:04]>"
    );
    assert_eq!(
        format_runtime_stderr_prefix("claude", "12:59:05"),
        "claude stderr [12:59:05]>"
    );
}

#[test]
fn runtime_stderr_filter_drops_codex_closed_stdin_tool_router_diagnostic() {
    assert!(!should_forward_runtime_stderr_line(
        "codex",
        "2026-05-18T09:28:47.554986Z ERROR codex_core::tools::router: error=write_stdin failed: stdin is closed for this session; rerun exec_command with tty=true to keep stdin open"
    ));
    assert!(should_forward_runtime_stderr_line(
        "codex",
        "2026-05-18T09:28:47.554986Z ERROR codex_core::tools::router: error=exec_command failed"
    ));
    assert!(should_forward_runtime_stderr_line(
        "claude",
        "write_stdin failed: stdin is closed for this session"
    ));
}

#[test]
fn parallel_agent_source_serializes_wire_contract() {
    let delegation = ParallelAgentProgress {
        detail: None,
        id: "delegation-1".to_owned(),
        source: ParallelAgentSource::Delegation,
        status: ParallelAgentStatus::Running,
        title: "Reviewer".to_owned(),
    };
    let tool = ParallelAgentProgress {
        detail: None,
        id: "toolu-1".to_owned(),
        source: ParallelAgentSource::Tool,
        status: ParallelAgentStatus::Completed,
        title: "Claude task".to_owned(),
    };

    let delegation_value = serde_json::to_value(&delegation).expect("serializes");
    let tool_value = serde_json::to_value(&tool).expect("serializes");

    assert_eq!(delegation_value["source"], json!("delegation"));
    assert_eq!(tool_value["source"], json!("tool"));
    assert_eq!(
        serde_json::from_value::<ParallelAgentProgress>(delegation_value)
            .expect("deserializes delegation source")
            .source,
        ParallelAgentSource::Delegation
    );
    assert_eq!(
        serde_json::from_value::<ParallelAgentProgress>(tool_value)
            .expect("deserializes tool source")
            .source,
        ParallelAgentSource::Tool
    );
}

#[test]
fn stamp_now_includes_seconds() {
    let timestamp = stamp_now();
    let parts: Vec<&str> = timestamp.split(':').collect();

    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0].len(), 2);
    assert_eq!(parts[1].len(), 2);
    assert_eq!(parts[2].len(), 2);
    assert!(
        parts
            .iter()
            .all(|part| part.chars().all(|ch| ch.is_ascii_digit()))
    );
}

#[test]
fn truncate_child_stdout_log_line_appends_ellipsis_only_when_needed() {
    assert_eq!(truncate_child_stdout_log_line("abcdef", 4), "abcd...");
    assert_eq!(truncate_child_stdout_log_line("abc", 4), "abc");
}

#[test]
fn shared_codex_bad_json_streak_failure_detail_trips_at_threshold() {
    assert_eq!(
        shared_codex_bad_json_streak_failure_detail(
            SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES - 1,
            "warn"
        ),
        None
    );

    let detail = shared_codex_bad_json_streak_failure_detail(
        SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES,
        &"x".repeat(SHARED_CODEX_STDOUT_LOG_PREVIEW_MAX_CHARS + 5),
    )
    .expect("threshold should produce a failure detail");
    assert!(detail.contains(&format!(
        "{} consecutive non-JSON stdout lines",
        SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES
    )));
    // The user-facing detail must NOT include the raw child stdout preview.
    assert!(
        !detail.contains("xxx"),
        "raw child stdout content should not appear in user-facing failure detail"
    );
}

impl TurnRecorder for TestRecorder {
    fn native_tool_activity(&mut self, key: Option<&str>, is_command: bool) -> Result<()> {
        self.native_tool_activities
            .push((key.map(str::to_owned), is_command));
        Ok(())
    }
    fn note_external_session(&mut self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    fn push_text(&mut self, text: &str) -> Result<()> {
        self.texts.push(text.to_owned());
        Ok(())
    }

    fn push_subagent_result(
        &mut self,
        title: &str,
        summary: &str,
        _conversation_id: Option<&str>,
        _turn_id: Option<&str>,
    ) -> Result<()> {
        self.subagent_results
            .push((title.to_owned(), summary.to_owned()));
        self.texts.push(format!("{title}\n{summary}"));
        Ok(())
    }

    fn push_approval(&mut self, title: &str, command: &str, detail: &str) -> Result<()> {
        self.approvals
            .push((title.to_owned(), command.to_owned(), detail.to_owned()));
        Ok(())
    }

    fn push_thinking(&mut self, title: &str, lines: Vec<String>) -> Result<()> {
        self.thinking.push((title.to_owned(), lines));
        Ok(())
    }

    fn push_diff(
        &mut self,
        file_path: &str,
        summary: &str,
        diff: &str,
        change_type: ChangeType,
    ) -> Result<()> {
        self.diffs.push((
            file_path.to_owned(),
            summary.to_owned(),
            diff.to_owned(),
            change_type,
        ));
        Ok(())
    }

    fn text_delta(&mut self, delta: &str) -> Result<()> {
        if !self.streaming_text_active {
            self.streaming_text_delta_start = Some(self.text_deltas.len());
            self.streaming_text_active = true;
        }
        self.text_deltas.push(delta.to_owned());
        Ok(())
    }

    fn replace_streaming_text(&mut self, text: &str) -> Result<()> {
        if let Some(start) = self.streaming_text_delta_start {
            self.text_deltas.truncate(start);
            self.text_deltas.push(text.to_owned());
            self.streaming_text_active = true;
            return Ok(());
        }

        self.texts.push(text.to_owned());
        Ok(())
    }

    fn finish_streaming_text(&mut self) -> Result<()> {
        self.streaming_text_delta_start = None;
        self.streaming_text_active = false;
        self.finish_streaming_text_calls += 1;
        Ok(())
    }

    fn reset_turn_state(&mut self) -> Result<()> {
        self.reset_turn_state_calls += 1;
        self.finish_streaming_text()
    }

    fn command_started(&mut self, _key: &str, command: &str) -> Result<()> {
        self.commands
            .push((command.to_owned(), String::new(), CommandStatus::Running));
        Ok(())
    }

    fn command_completed(
        &mut self,
        _key: &str,
        command: &str,
        output: &str,
        status: CommandStatus,
    ) -> Result<()> {
        self.commands
            .push((command.to_owned(), output.to_owned(), status));
        Ok(())
    }

    fn command_started_in(
        &mut self,
        key: &str,
        command: &str,
        ran: Option<&str>,
        cwd: Option<&str>,
    ) -> Result<()> {
        self.command_starts.push((
            key.to_owned(),
            ran.map(str::to_owned),
            cwd.map(str::to_owned),
        ));
        self.command_started(key, command)
    }

    fn command_described(&mut self, key: &str, ran: Option<&str>, cwd: Option<&str>) -> Result<()> {
        self.command_descriptions.push((
            key.to_owned(),
            ran.map(str::to_owned),
            cwd.map(str::to_owned),
        ));
        Ok(())
    }

    fn command_completed_with_exit(
        &mut self,
        key: &str,
        command: &str,
        output: &str,
        status: CommandStatus,
        exit: EngramCommandExit,
    ) -> Result<()> {
        self.command_exits.push((key.to_owned(), exit));
        self.command_completed(key, command, output, status)
    }

    fn command_abandoned(&mut self, key: &str) -> Result<()> {
        self.abandoned_commands.push(key.to_owned());
        Ok(())
    }

    fn upsert_parallel_agents(
        &mut self,
        _key: &str,
        agents: &[ParallelAgentProgress],
    ) -> Result<()> {
        self.parallel_agents.push(agents.to_vec());
        Ok(())
    }

    fn error(&mut self, detail: &str) -> Result<()> {
        self.errors.push(detail.to_owned());
        Ok(())
    }
}

impl CodexTurnRecorder for TestRecorder {
    fn push_codex_approval(
        &mut self,
        title: &str,
        command: &str,
        detail: &str,
        approval: CodexPendingApproval,
    ) -> Result<()> {
        self.approvals
            .push((title.to_owned(), command.to_owned(), detail.to_owned()));
        self.codex_approvals.push((
            title.to_owned(),
            command.to_owned(),
            detail.to_owned(),
            approval,
        ));
        Ok(())
    }

    fn push_codex_user_input_request(
        &mut self,
        title: &str,
        detail: &str,
        questions: Vec<UserInputQuestion>,
        request: CodexPendingUserInput,
    ) -> Result<()> {
        self.codex_user_input_requests.push((
            title.to_owned(),
            detail.to_owned(),
            questions,
            request,
        ));
        Ok(())
    }

    fn push_codex_mcp_elicitation_request(
        &mut self,
        title: &str,
        detail: &str,
        request: McpElicitationRequestPayload,
        pending: CodexPendingMcpElicitation,
    ) -> Result<()> {
        self.codex_mcp_elicitation_requests.push((
            title.to_owned(),
            detail.to_owned(),
            request,
            pending,
        ));
        Ok(())
    }

    fn push_codex_app_request(
        &mut self,
        title: &str,
        detail: &str,
        method: &str,
        params: Value,
        pending: CodexPendingAppRequest,
    ) -> Result<()> {
        self.codex_app_requests.push((
            title.to_owned(),
            detail.to_owned(),
            method.to_owned(),
            params,
            pending,
        ));
        Ok(())
    }
}

#[test]
fn shared_codex_app_server_event_matches_active_turn_covers_turn_id_and_turnless_events() {
    assert!(!shared_codex_app_server_event_matches_active_turn(
        None, false, None
    ));
    assert!(!shared_codex_app_server_event_matches_active_turn(
        Some("turn-1"),
        false,
        Some("turn-1")
    ));
    assert!(shared_codex_app_server_event_matches_active_turn(
        Some("turn-1"),
        true,
        Some("turn-1")
    ));
    assert!(!shared_codex_app_server_event_matches_active_turn(
        Some("turn-1"),
        false,
        Some("turn-2")
    ));
    assert!(shared_codex_app_server_event_matches_active_turn(
        Some("turn-1"),
        true,
        None
    ));
    assert!(!shared_codex_app_server_event_matches_active_turn(
        Some("turn-1"),
        false,
        None
    ));
}

#[test]
fn clear_shared_codex_turn_recorder_state_resets_all_fields() {
    let mut recorder_state = SessionRecorderState {
        command_messages: HashMap::from([("cmd-1".to_owned(), "Running".to_owned())]),
        parallel_agents_messages: HashMap::from([("parallel-1".to_owned(), "Working".to_owned())]),
        streaming_text_message_id: Some("message-1".to_owned()),
        ..SessionRecorderState::default()
    };

    clear_shared_codex_turn_recorder_state(&mut recorder_state);

    assert!(recorder_state.command_messages.is_empty());
    assert!(recorder_state.parallel_agents_messages.is_empty());
    assert_eq!(recorder_state.streaming_text_message_id, None);
}

#[test]
fn clear_shared_codex_turn_session_state_resets_turn_local_fields_and_preserves_thread_id() {
    let (watchdog_cancel_tx, watchdog_cancel_rx) = mpsc::channel();
    let mut session_state = SharedCodexSessionState {
        attachment: Arc::default(),
        reviewer_mcp_setup_started: None,
        reviewer_mcp_failure: None,
        reviewer_mcp_gate: None,
        pending_thread_setup: Some(PendingCodexThreadSetup {
            request_id: "thread-start-1".to_owned(),
            command: CodexPromptCommand {
                active_turn_generation: 0,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: "/tmp".to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: "parked prompt".to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        }),
        pending_turn_start_request_id: Some("turn-start-1".to_owned()),
        turn_started_watchdog_cancel_tx: Some(watchdog_cancel_tx),
        turn_started_before_response: true,
        turn_id_provisional: false,
        deferred_terminals: Vec::new(),
        launch_calls: Default::default(),
        terminal_identity_unresolved: false,
        retired_turn_ids: VecDeque::new(),
        active_turn_generation: None,
        recorder: SessionRecorderState {
            command_messages: HashMap::from([("cmd-1".to_owned(), "Running".to_owned())]),
            parallel_agents_messages: HashMap::from([(
                "parallel-1".to_owned(),
                "Working".to_owned(),
            )]),
            streaming_text_message_id: Some("message-1".to_owned()),
            ..SessionRecorderState::default()
        },
        thread_id: Some("thread-1".to_owned()),
        turn_id: Some("turn-1".to_owned()),
        completed_turn_id: Some("turn-0".to_owned()),
        turn_started: true,
        turn_started_at: Some(std::time::Instant::now()),
        turn_state: CodexTurnState {
            launcher_output: HashMap::new(),
            current_agent_message_id: Some("assistant-1".to_owned()),
            streamed_agent_message_text_by_item_id: HashMap::from([(
                "item-1".to_owned(),
                "hello".to_owned(),
            )]),
            streamed_agent_message_item_ids: HashSet::from(["item-1".to_owned()]),
            pending_subagent_results: vec![PendingSubagentResult {
                title: "Worker".to_owned(),
                summary: "Done".to_owned(),
                conversation_id: Some("conversation-1".to_owned()),
                turn_id: Some("turn-1".to_owned()),
            }],
            assistant_output_started: true,
            first_visible_assistant_message_id: Some("visible-1".to_owned()),
            remote_compaction_progressed: false,
        },
    };

    clear_shared_codex_turn_session_state(&mut session_state);

    assert!(
        session_state.pending_thread_setup.is_none(),
        "the per-turn reset must drop the in-flight setup AND the prompt parked on \
         it — they are one value so a later setup cannot inherit a dead command"
    );
    assert_eq!(session_state.pending_turn_start_request_id, None);
    assert!(session_state.turn_started_watchdog_cancel_tx.is_none());
    assert!(!session_state.turn_started_before_response);
    assert!(matches!(
        recv_within_guard(&watchdog_cancel_rx, "watchdog_cancel_rx publication"),
        Ok(())
    ));
    assert_eq!(session_state.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(session_state.turn_id, None);
    assert!(session_state.turn_started_at.is_none());
    assert_eq!(session_state.completed_turn_id, None);
    assert!(!session_state.turn_started);
    assert_eq!(session_state.turn_state.current_agent_message_id, None);
    assert!(
        session_state
            .turn_state
            .streamed_agent_message_text_by_item_id
            .is_empty()
    );
    assert!(
        session_state
            .turn_state
            .streamed_agent_message_item_ids
            .is_empty()
    );
    assert!(session_state.turn_state.pending_subagent_results.is_empty());
    assert!(!session_state.turn_state.assistant_output_started);
    assert_eq!(
        session_state.turn_state.first_visible_assistant_message_id,
        None
    );
    assert!(session_state.recorder.command_messages.is_empty());
    assert!(session_state.recorder.parallel_agents_messages.is_empty());
    assert_eq!(session_state.recorder.streaming_text_message_id, None);
}

fn accept_test_connection(listener: &std::net::TcpListener, label: &str) -> std::net::TcpStream {
    listener
        .set_nonblocking(true)
        .expect("test listener should support nonblocking mode");
    let publication = phase_sync::PollGuard::new();
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream
                    .set_nonblocking(false)
                    .expect("accepted test socket should support blocking mode");
                return stream;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                publication.wait(format_args!("{label}: test connection accepted"));
            }
            Err(err) => panic!("{label} failed to accept a connection: {err}"),
        }
    }
}

fn join_test_server(server: std::thread::JoinHandle<()>) {
    if let Err(panic) = server.join() {
        std::panic::resume_unwind(panic);
    }
}

struct TestHttpRequest {
    request_line: String,
    body: String,
}

fn read_test_http_request(stream: &mut std::net::TcpStream) -> TestHttpRequest {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let bytes_read = stream.read(&mut chunk).expect("request should read");
        assert!(bytes_read > 0, "request closed before headers completed");
        buffer.extend_from_slice(&chunk[..bytes_read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]);
    let request_line = headers
        .lines()
        .next()
        .expect("request line should exist")
        .to_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then_some(value.trim())
                .and_then(|value| value.parse::<usize>().ok())
        })
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let bytes_read = stream.read(&mut chunk).expect("request body should read");
        if bytes_read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..bytes_read]);
    }
    let body =
        String::from_utf8_lossy(&buffer[body_start..body_start + content_length]).to_string();

    TestHttpRequest { request_line, body }
}

fn write_test_http_response(
    stream: &mut std::net::TcpStream,
    status: StatusCode,
    content_type: &str,
    body: &str,
) {
    if let Err(error) = try_write_test_http_response(stream, status, content_type, body) {
        panic!("test response should write and shut down: {error:?}");
    }
}

/// `write_test_http_response` for a response the product may abandon. A
/// remote create whose remote is replaced mid-request rejects the response
/// once its headers arrive, without reading the body, and its client may
/// then close the connection, abortively when unread bytes remain, which
/// resets it before the write side shuts down. A peer that has gone is
/// therefore no fixture failure here: whether the product used the response
/// is for the test's own assertions to judge. Any other error still fails.
fn write_test_http_response_peer_may_abandon(
    stream: &mut std::net::TcpStream,
    status: StatusCode,
    content_type: &str,
    body: &str,
) {
    if let Err(error) = try_write_test_http_response(stream, status, content_type, body) {
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::NotConnected
            ),
            "test response should reach the peer or find it gone: {error:?}"
        );
    }
}

/// Writes one complete response and shuts the write side down.
fn try_write_test_http_response(
    stream: &mut std::net::TcpStream,
    status: StatusCode,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("OK"),
        content_type,
        body.len(),
    );
    stream.write_all(headers.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    stream.shutdown(std::net::Shutdown::Write)
}

pub(crate) fn test_app_state() -> AppState {
    let server_instance_id = Uuid::new_v4().to_string();
    let test_temp_root = Arc::new(TestTempRoot::create("termal-test-state"));
    let default_workdir = test_temp_root.path().to_string_lossy().into_owned();
    let persistence_path = test_temp_root.path().join("termal.sqlite");
    // Most tests do not exercise mailboxes. Keeping the production-shaped
    // persistent SQLite connection open in every retained test AppState
    // exhausts macOS's default 256-fd limit before the full suite completes.
    // Mailbox tests opt into a real isolated store explicitly.
    let mailbox_store = Arc::new(MailboxStore::disabled_for_tests());
    // Same fd-cascade rule for the board store: no real SQLite connection in
    // retained test AppStates; board tests opt into a real isolated
    // store explicitly, exactly like mailbox tests.
    let coordination_board_store = Arc::new(CoordinationBoardStore::disabled_for_tests());

    // This constructor bypasses AppState::new_with_paths. Mirror its private
    // host launch policy before fixtures enable Engram or replay an intent.
    let mut inner = StateInner::new();
    let seed = test_sqlite_state_seed();
    let mut state_bytes = seed.bytes.clone();
    let host_id = Uuid::new_v4().to_string();
    assert_eq!(host_id.len(), 36);
    state_bytes[seed.host_id_offset..seed.host_id_offset + host_id.len()]
        .copy_from_slice(host_id.as_bytes());
    assert_ordinary_dir(test_temp_root.path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(test_temp_root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    write_new_regular_file(&persistence_path, &state_bytes);
    finish_sqlite_state_file_setup(&persistence_path, Ok(())).unwrap();
    inner
        .metadata_predecessor
        .store(seed.generation, std::sync::atomic::Ordering::Release);
    inner.engram_host_adapter = Arc::new(EngramHostAdapter::new(
        engram_host_workdir(&persistence_path).expect("fixture persistence directory"),
    ));
    let persist_observer = Arc::new(PersistObserver::default());
    persist_observer.attach_state_inner(&mut inner);

    let delegation_inventory_ready = Arc::new(std::sync::atomic::AtomicBool::new(
        inner.delegation_inventory_complete(),
    ));

    AppState {
        server_instance_id: server_instance_id.clone(),
        default_workdir: default_workdir.clone(),
        local_http_base_url: Arc::new(Mutex::new(None)),
        persistence_path: Arc::new(persistence_path),
        mailbox_store,
        coordination_board_store,
        orchestrator_templates_path: Arc::new(test_temp_root.path().join("orchestrators.json")),
        orchestrator_templates_lock: Arc::new(Mutex::new(())),
        engram_carried_poll_lock: Arc::new(Mutex::new(())),
        runtime_retry_slots: RuntimeRetrySlots::default(),
        state_broadcast_senders: StateBroadcastSenders {
            stream_events: broadcast::channel(16).0,
            native_stream_events: broadcast::channel(16).0,
            legacy_state_subscribers: Arc::default(),
            native_only_subscribers: Arc::default(),
            full_state_request_generation: Arc::default(),
            diff_counters: Arc::default(),
            state_events: broadcast::channel(16).0,
            delta_events: broadcast::channel(16).0,
            state_diff_events: broadcast::channel(16).0,
        },
        file_events: broadcast::channel(16).0,
        file_events_revision: Arc::new(AtomicU64::new(0)),
        persist_tx: mpsc::channel().0,
        persist_observer,
        // Tests skip the real persist worker; the test constructor owns no
        // background thread to join, so the handle stays `None` and
        // `shutdown_persist_blocking` is a no-op.
        persist_thread_handle: Arc::new(Mutex::new(None)),
        // Test constructors don't spawn the persist worker — keep
        // `alive=true` so the production-shaped fallback (when
        // `persist_tx.send` succeeds, async path; otherwise sync) drives
        // tests just like before. Production tests that exercise the
        // shutdown path explicitly flip this to `false`.
        persist_worker_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        shutdown_signal_tx: Arc::new(tokio::sync::watch::channel(false).0),
        runtime_observation_lifetime: Arc::new(EngramRuntimeObservationLifetime::default()),
        persist_settlement_lifetime: Arc::new(PersistSettlementLifetime::default()),
        capture_lifetime: Arc::new(CaptureLifetime::with_test_root(Some(
            test_temp_root.clone(),
        ))),
        state_broadcast_mailbox: None,
        state_broadcast_worker: None,
        telegram_relay_runtime: Arc::new(Mutex::new(TelegramRelayRuntime::default())),
        shared_codex_runtime: Arc::new(Mutex::new(None)),
        shared_codex_read_only_runtime: Arc::new(Mutex::new(None)),
        shared_codex_workspace_write_runtime: Arc::new(Mutex::new(None)),
        owned_codex_servers: OwnedCodexServerRegistry::default(),
        codex_account: Arc::default(),
        codex_token_usage: Arc::default(),
        shared_codex_exit_claims: Arc::new(Mutex::new(HashSet::new())),
        agent_runtime_spawning_enabled: false,
        test_acp_runtime_overrides: Arc::new(Mutex::new(Vec::new())),
        test_agent_setup_failures: Arc::new(Mutex::new(Vec::new())),
        test_federation_durability_clock: EngramBudgetClock::Real,
        agent_readiness_cache: Arc::new(RwLock::new(fresh_agent_readiness_cache(&default_workdir))),
        agent_readiness_refresh_lock: Arc::new(Mutex::new(())),
        remote_registry: test_remote_registry(),
        federation_peer_handles: FederationPeerHandles::default(),
        host_utilization: Arc::new(host::utilization::Cache::default()),
        federation_executor_wake_signal: Arc::new(FederationExecutorWakeSignal::default()),
        test_run_phase_traces: TestRunPhaseTraces::default(),
        remote_sse_fallback_resynced_revision: Arc::new(Mutex::new(HashMap::new())),
        remote_delta_replay_cache: Arc::new(Mutex::new(RemoteDeltaReplayCache::default())),
        remote_delta_hydrations_in_flight: Arc::new(Mutex::new(HashSet::new())),
        remote_lifecycle_actions_in_flight: Arc::new(Mutex::new(HashSet::new())),
        terminal_local_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
            TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT,
        )),
        terminal_remote_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
            TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT,
        )),
        acceptance_evaluation_submit_permits: Arc::new(tokio::sync::Semaphore::new(
            ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY,
        )),
        stopping_orchestrator_ids: Arc::new(Mutex::new(HashSet::new())),
        stopping_orchestrator_session_ids: Arc::new(Mutex::new(HashMap::new())),
        delegation_inventory_ready,
        inner: Arc::new(timed_fixture_state_mutex(inner, &server_instance_id)),
        test_temp_root: Some(test_temp_root),
    }
}

fn test_remote_registry() -> Arc<RemoteRegistry> {
    Arc::new(
        std::thread::spawn(RemoteRegistry::new)
            .join()
            .expect("remote registry init thread panicked")
            .expect("remote registry should initialize"),
    )
}

static TEST_HOME_ENV_MUTEX: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

fn test_missing_shared_codex_home() -> PathBuf {
    test_temp_dir().join(format!(
        "termal-missing-shared-codex-home-{}",
        Uuid::new_v4()
    ))
}

struct ScopedEnvVar {
    key: &'static str,
    original: Option<std::ffi::OsString>,
}

impl ScopedEnvVar {
    #[cfg(windows)]
    fn set_path(key: &'static str, value: &FsPath) -> Self {
        let original = std::env::var_os(key);
        unsafe {
            std::env::set_var(key, value.as_os_str());
        }
        Self { key, original }
    }

    /// Unsets `key` for the scope of the returned guard, saving any
    /// current value so it is restored on drop. Used by tests that assert
    /// "function X returns None when this env var is not set" to isolate
    /// from sibling tests that may have set the same var in the process
    /// env (or from the developer's own shell env). Must be called while
    /// holding `TEST_HOME_ENV_MUTEX` when the var affects any path read
    /// via `HOME` / `USERPROFILE` — otherwise the remove races against
    /// other env-mutating tests.
    fn remove(key: &'static str) -> Self {
        let original = std::env::var_os(key);
        unsafe {
            std::env::remove_var(key);
        }
        Self { key, original }
    }
}

impl Drop for ScopedEnvVar {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = self.original.as_ref() {
                std::env::set_var(self.key, value);
            } else {
                std::env::remove_var(self.key);
            }
        }
    }
}

fn write_test_codex_threads_db(
    codex_home: &FsPath,
    rows: &[(
        &str,
        &str,
        &str,
        &str,
        &str,
        i64,
        Option<&str>,
        Option<&str>,
        i64,
    )],
) {
    fs::create_dir_all(codex_home).expect("test Codex home should be created");
    let connection =
        rusqlite::Connection::open(codex_home.join("state_5.sqlite")).expect("db should open");
    connection
        .execute_batch(
            "create table threads (
                id text primary key,
                cwd text not null,
                title text not null,
                sandbox_policy text not null,
                approval_mode text not null,
                archived integer not null,
                model text,
                reasoning_effort text,
                source text not null default 'cli',
                thread_source text,
                updated_at integer not null
            );",
        )
        .expect("threads table should be created");

    for (
        id,
        cwd,
        title,
        sandbox_policy,
        approval_mode,
        archived,
        model,
        reasoning_effort,
        updated_at,
    ) in rows
    {
        connection
            .execute(
                "insert into threads (
                    id, cwd, title, sandbox_policy, approval_mode, archived, model, reasoning_effort, updated_at
                ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![
                    id,
                    cwd,
                    title,
                    sandbox_policy,
                    approval_mode,
                    archived,
                    model,
                    reasoning_effort,
                    updated_at
                ],
            )
            .expect("thread row should insert");
    }
}

fn sqlite_metadata_state_value(path: &FsPath) -> Value {
    let connection = rusqlite::Connection::open(path).expect("sqlite state should open");
    let encoded = read_persisted_metadata_json(&connection)
        .expect("sqlite metadata authority should read")
        .expect("sqlite metadata state should exist");
    serde_json::from_str(&encoded).expect("sqlite metadata state should deserialize")
}

fn test_session_id(state: &AppState, agent: Agent) -> String {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner.create_session(
        agent,
        Some("Test".to_owned()),
        state.default_workdir.clone(),
        None,
        None,
    );
    let session_id = record.session.id.clone();
    state.commit_locked(&mut inner).unwrap();
    session_id
}

fn create_test_project(state: &AppState, root_path: &FsPath, name: &str) -> String {
    state
        .create_project(CreateProjectRequest {
            name: Some(name.to_owned()),
            root_path: root_path.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap()
        .project_id
}

fn create_test_project_session(
    state: &AppState,
    agent: Agent,
    project_id: &str,
    workdir: &FsPath,
) -> String {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner.create_session(
        agent,
        Some("Test".to_owned()),
        workdir.to_string_lossy().into_owned(),
        Some(project_id.to_owned()),
        None,
    );
    let session_id = record.session.id.clone();
    state.commit_locked(&mut inner).unwrap();
    session_id
}

fn create_test_remote_project(
    state: &AppState,
    remote: &RemoteConfig,
    root_path: &str,
    name: &str,
    remote_project_id: &str,
) -> String {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    if inner.find_remote(&remote.id).is_none() {
        inner.preferences.remotes.push(remote.clone());
    }
    let project = inner.create_project(
        Some(name.to_owned()),
        root_path.to_owned(),
        remote.id.clone(),
    );
    let index = inner
        .projects
        .iter()
        .position(|candidate| candidate.id == project.id)
        .expect("remote project should exist");
    inner.projects[index].remote_project_id = Some(remote_project_id.to_owned());
    state.commit_locked(&mut inner).unwrap();
    let remotes = inner.preferences.remotes.clone();
    let publication = state.remote_registry.publish_configs(&remotes);
    drop(inner);
    state.remote_registry.finish_config_publication(publication);
    project.id
}

#[derive(Clone, Copy)]
enum TestRemoteBridgeOwnership {
    RequestOnly,
    Claimed,
}

fn insert_test_remote_connection(
    state: &AppState,
    remote: &RemoteConfig,
    forwarded_port: u16,
    bridge_ownership: TestRemoteBridgeOwnership,
) {
    let remotes = state
        .inner
        .lock()
        .expect("state mutex poisoned")
        .preferences
        .remotes
        .clone();
    state.remote_registry.reconcile(&remotes);
    state
        .remote_registry
        .connections
        .lock()
        .expect("remote registry mutex poisoned")
        .insert(
            remote.id.clone(),
            Arc::new(RemoteConnection {
                config: remote.clone(),
                authority_generation: 0,
                retired: AtomicBool::new(false),
                state_continuity_generation: AtomicU64::new(1),
                forwarded_port,
                process: Mutex::new(None),
                // Finite request fixtures must not impersonate a live bridge:
                // settings replacement would otherwise schedule real SSH
                // retry workers against their fake endpoint. Tests whose
                // production path explicitly starts a bridge opt into Claimed
                // ownership solely to suppress that detached worker.
                event_bridge_started: AtomicBool::new(matches!(
                    bridge_ownership,
                    TestRemoteBridgeOwnership::Claimed
                )),
                event_bridge_shutdown: AtomicBool::new(false),
                event_stream_status: AtomicU8::new(0),
            }),
        );
}

/// Test fixture that keeps full sessions available to targeted-response tests
/// while serializing/converting through the canonical transcript-free broad
/// state contract.
#[derive(Clone)]
struct TestRemoteState {
    state: StateResponse,
    sessions: Vec<Session>,
}

impl TestRemoteState {
    fn session_summaries(&self) -> Vec<StateSessionSummary> {
        self.sessions
            .iter()
            .map(test_state_session_summary_from_session)
            .collect()
    }

    fn into_state_response(mut self) -> StateResponse {
        self.state.sessions = self.session_summaries();
        self.state
    }

    fn as_state_response(&self) -> StateResponse {
        self.clone().into_state_response()
    }
}

impl std::ops::Deref for TestRemoteState {
    type Target = StateResponse;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl std::ops::DerefMut for TestRemoteState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

impl Serialize for TestRemoteState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.as_state_response().serialize(serializer)
    }
}

fn sample_remote_orchestrator_state(
    remote_project_id: &str,
    root_path: &str,
    revision: u64,
    status: OrchestratorInstanceStatus,
) -> TestRemoteState {
    let draft = sample_orchestrator_template_draft();
    let template = OrchestratorTemplate {
        id: "remote-template-1".to_owned(),
        name: draft.name.clone(),
        description: draft.description.clone(),
        project_id: Some(remote_project_id.to_owned()),
        sessions: draft.sessions.clone(),
        transitions: draft.transitions.clone(),
        created_at: "2026-04-03 10:00:00".to_owned(),
        updated_at: "2026-04-03 10:00:00".to_owned(),
    };
    let remote_session_ids_by_template_session_id = draft
        .sessions
        .iter()
        .enumerate()
        .map(|(index, session)| (session.id.clone(), format!("remote-session-{}", index + 1)))
        .collect::<HashMap<_, _>>();
    let sessions = draft
        .sessions
        .iter()
        .map(|template_session| {
            let agent = template_session.agent;
            let mut session = Session {
                body_seq: None,
                body_seq_epoch: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                kimi_current_mode: None,
                id: remote_session_ids_by_template_session_id[&template_session.id].clone(),
                name: template_session.name.clone(),
                role: None,
                emoji: agent.avatar().to_owned(),
                agent,
                workdir: root_path.to_owned(),
                project_id: Some(remote_project_id.to_owned()),
                remote_id: None,
                model: template_session
                    .model
                    .clone()
                    .unwrap_or_else(|| agent.default_model().to_owned()),
                model_options: Vec::new(),
                approval_policy: None,
                reasoning_effort: None,
                codex_fast_mode: false,
                sandbox_mode: None,
                cursor_mode: agent
                    .supports_cursor_mode()
                    .then_some(default_cursor_mode()),
                claude_effort: agent
                    .supports_claude_approval_mode()
                    .then_some(ClaudeEffortLevel::Default),
                claude_approval_mode: agent
                    .supports_claude_approval_mode()
                    .then_some(default_claude_approval_mode()),
                gemini_approval_mode: agent
                    .supports_gemini_approval_mode()
                    .then_some(default_gemini_approval_mode()),
                opencode_model: agent
                    .supports_opencode_settings()
                    .then(|| OPENCODE_CONFIG_AUTO.to_owned()),
                opencode_effort: agent
                    .supports_opencode_settings()
                    .then(|| OPENCODE_CONFIG_AUTO.to_owned()),
                opencode_current_effort: None,
                opencode_effort_options: Vec::new(),
                kimi_effort: None,
                kimi_current_effort: None,
                kimi_effort_options: Vec::new(),
                gemini_reasoning: GeminiReasoning::default(),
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
                preview: format!("Remote {} ready.", template_session.name),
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
            };
            if session.agent.supports_codex_prompt_settings() {
                session.approval_policy = Some(default_codex_approval_policy());
                session.reasoning_effort = Some(default_codex_reasoning_effort());
                session.sandbox_mode = Some(default_codex_sandbox_mode());
            }
            session
        })
        .collect::<Vec<_>>();
    let pending_transitions = if status == OrchestratorInstanceStatus::Stopped {
        Vec::new()
    } else {
        let transition = draft
            .transitions
            .first()
            .expect("sample draft should include a transition");
        vec![PendingTransition {
            id: "remote-pending-1".to_owned(),
            transition_id: transition.id.clone(),
            source_session_id: remote_session_ids_by_template_session_id
                [&transition.from_session_id]
                .clone(),
            destination_session_id: remote_session_ids_by_template_session_id
                [&transition.to_session_id]
                .clone(),
            completion_revision: 7,
            rendered_prompt: "Review the implementation.".to_owned(),
            created_at: "2026-04-03 10:05:00".to_owned(),
        }]
    };
    TestRemoteState {
        sessions,
        state: StateResponse {
            remote_transport_statuses: Vec::new(),
            revision,
            // Tests simulate a remote snapshot; a stable stub id is fine
            // since remote-state sync doesn't consume the field today.
            server_instance_id: "remote-test-instance".to_owned(),
            codex: CodexState::default(),
            agent_readiness: Vec::new(),
            preferences: AppPreferences::default(),
            projects: Vec::new(),
            workspaces: Vec::new(),
            orchestrators: vec![OrchestratorInstance {
                id: "remote-orchestrator-1".to_owned(),
                remote_id: None,
                remote_orchestrator_id: None,
                template_id: template.id.clone(),
                project_id: remote_project_id.to_owned(),
                template_snapshot: template,
                status,
                session_instances: draft
                    .sessions
                    .iter()
                    .map(|template_session| OrchestratorSessionInstance {
                        template_session_id: template_session.id.clone(),
                        session_id: remote_session_ids_by_template_session_id[&template_session.id]
                            .clone(),
                        last_completion_revision: None,
                        last_delivered_completion_revision: None,
                    })
                    .collect(),
                pending_transitions,
                created_at: "2026-04-03 10:00:00".to_owned(),
                error_message: None,
                completed_at: (status == OrchestratorInstanceStatus::Stopped)
                    .then_some("2026-04-03 10:15:00".to_owned()),
                stop_in_progress: false,
                active_session_ids_during_stop: None,
                stopped_session_ids_during_stop: Vec::new(),
            }],
            sessions: Vec::new(),
            mirrored_delegation_child_ids: Vec::new(),
            queue_pause_reasons: BTreeMap::new(),
            delegations: Vec::new(),
            delegation_waits: Vec::new(),
            test_run_overview: TestRunOverviewSnapshot::default(),
            test_run_waits: Vec::new(),
            session_waits_seq: 0,
            session_waits: Default::default(),
            pending_engram_mcp_revocation_session_ids: Vec::new(),
        },
    }
}

fn test_state_session_summary_from_session(session: &Session) -> StateSessionSummary {
    StateSessionSummary {
        test_run_activity: SessionTestRunActivitySnapshot::default(),
        mailbox_participant_id: None,
        body_seq: session.body_seq,
        body_seq_epoch: session.body_seq_epoch.clone(),
        opencode_approval_mode: session.opencode_approval_mode,
        id: session.id.clone(),
        name: session.name.clone(),
        role: session.role.clone(),
        emoji: session.emoji.clone(),
        agent: session.agent,
        workdir: session.workdir.clone(),
        project_id: session.project_id.clone(),
        remote_id: session.remote_id.clone(),
        model: session.model.clone(),
        model_options: session.model_options.clone(),
        approval_policy: session.approval_policy,
        reasoning_effort: session.reasoning_effort,
        codex_fast_mode: session.codex_fast_mode,
        sandbox_mode: session.sandbox_mode,
        cursor_mode: session.cursor_mode,
        claude_effort: session.claude_effort,
        claude_approval_mode: session.claude_approval_mode,
        gemini_approval_mode: session.gemini_approval_mode,
        opencode_model: session.opencode_model.clone(),
        opencode_effort: session.opencode_effort.clone(),
        opencode_current_effort: session.opencode_current_effort.clone(),
        opencode_effort_options: session.opencode_effort_options.clone(),
        kimi_effort: session.kimi_effort.clone(),
        kimi_current_effort: session.kimi_current_effort.clone(),
        kimi_effort_options: session.kimi_effort_options.clone(),
        gemini_reasoning: session.gemini_reasoning.clone(),
        kimi_approval_mode: session.kimi_approval_mode,
        kimi_mode: session.kimi_mode,
        kimi_current_mode: session.kimi_current_mode.clone(),
        opencode_mode: session.opencode_mode.clone(),
        opencode_current_mode: session.opencode_current_mode.clone(),
        opencode_mode_options: session.opencode_mode_options.clone(),
        external_session_id: session.external_session_id.clone(),
        agent_commands_revision: session.agent_commands_revision,
        codex_thread_state: session.codex_thread_state,
        live_activity: session.live_activity.clone(),
        status: session.status,
        preview: session.preview.clone(),
        message_count: session.message_count,
        markers: session.markers.clone(),
        queue_paused: session.queue_paused,
        provider_capacity_waiting: session.provider_capacity_waiting,
        source_tracking_recovery: session.source_tracking_recovery,
        queue_projection_hash: session.queue_projection_hash.clone(),
        session_mutation_stamp: session.session_mutation_stamp,
        parent_delegation_id: session.parent_delegation_id.clone(),
        mirrored_delegation_child: session.mirrored_delegation_child,
    }
}

fn run_git_test_command(repo_root: &FsPath, args: &[&str]) {
    let output = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("failed to run git {:?}: {err}", args));

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        panic!(
            "git {:?} failed with status {}.\nstdout: {}\nstderr: {}",
            args, output.status, stdout, stderr
        );
    }
}

fn run_git_test_command_output(repo_root: &FsPath, args: &[&str]) -> String {
    let output = git_command()
        .arg("-C")
        .arg(repo_root)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("failed to run git {:?}: {err}", args));

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        panic!(
            "git {:?} failed with status {}.\nstdout: {}\nstderr: {}",
            args, output.status, stdout, stderr
        );
    }

    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn assert_ordinary_dir(path: &FsPath) {
    let metadata = fs::symlink_metadata(path).unwrap();
    assert!(
        !metadata.file_type().is_symlink() && metadata.is_dir(),
        "fixture path must be an ordinary directory: {}",
        path.display()
    );
}

fn ensure_ordinary_dir_all(root: &FsPath, relative: &FsPath) {
    assert_ordinary_dir(root);
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            panic!("seed path must be relative: {}", relative.display());
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                assert!(
                    !metadata.file_type().is_symlink() && metadata.is_dir(),
                    "seed directory path must stay ordinary: {}",
                    current.display()
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).unwrap();
                assert_ordinary_dir(&current);
            }
            Err(err) => panic!("failed to inspect {}: {err}", current.display()),
        }
    }
}

fn write_new_regular_file(path: &FsPath, bytes: &[u8]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
}

pub(in crate::tests) struct GitRepoSeed {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl GitRepoSeed {
    pub(in crate::tests) fn capture(
        label: &str,
        init: impl FnOnce(&FsPath),
        roots: &[&str],
    ) -> Self {
        let seed = TestTempRoot::create(label);
        init(seed.path());
        assert_ordinary_dir(seed.path());
        assert_ordinary_dir(&seed.join(".git"));
        assert!(
            matches!(
                fs::symlink_metadata(seed.join(".git/objects/info/alternates")),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound
            ),
            "seed must not carry Git alternates"
        );
        let config = git_command()
            .arg("-C")
            .arg(seed.path())
            .args([
                "config",
                "--local",
                "--get-regexp",
                "core[.]worktree|include",
            ])
            .output()
            .unwrap();
        assert_eq!(
            config.status.code(),
            Some(1),
            "seed config must have no worktree override or include: {:?}",
            config
        );
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for relative in roots {
            let relative = FsPath::new(relative);
            if let Some(parent) = relative.parent() {
                if !parent.as_os_str().is_empty() {
                    let mut ancestor = seed.path().to_path_buf();
                    for component in parent.components() {
                        let std::path::Component::Normal(part) = component else {
                            panic!("seed path must be relative: {}", relative.display());
                        };
                        ancestor.push(part);
                        assert_ordinary_dir(&ancestor);
                    }
                }
            }
            Self::snapshot(seed.path(), relative, &mut dirs, &mut files);
        }
        Self { dirs, files }
    }

    fn snapshot(
        root: &FsPath,
        relative: &FsPath,
        dirs: &mut Vec<PathBuf>,
        files: &mut Vec<(PathBuf, Vec<u8>)>,
    ) {
        let path = root.join(relative);
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(
            !metadata.file_type().is_symlink(),
            "seed contains a link: {}",
            path.display()
        );
        if metadata.is_dir() {
            dirs.push(relative.to_owned());
            for entry in fs::read_dir(&path).unwrap() {
                Self::snapshot(
                    root,
                    &relative.join(entry.unwrap().file_name()),
                    dirs,
                    files,
                );
            }
        } else {
            assert!(
                metadata.is_file(),
                "seed contains a special file: {}",
                path.display()
            );
            assert_ne!(
                path.extension().and_then(|value| value.to_str()),
                Some("lock")
            );
            files.push((relative.to_owned(), fs::read(path).unwrap()));
        }
    }

    pub(in crate::tests) fn materialize(&self, root: &FsPath) {
        assert_ordinary_dir(root);
        let git_entry = root.join(".git");
        match fs::symlink_metadata(&git_entry) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(metadata) => {
                assert!(
                    !metadata.file_type().is_symlink() && metadata.is_dir(),
                    "destination .git must be an ordinary empty directory when pre-created: {}",
                    git_entry.display()
                );
                assert!(
                    fs::read_dir(&git_entry).unwrap().next().is_none(),
                    "destination already contains Git metadata: {}",
                    root.display()
                );
            }
            Err(err) => panic!("failed to inspect {}: {err}", git_entry.display()),
        }
        for dir in &self.dirs {
            ensure_ordinary_dir_all(root, dir);
        }
        for (relative, bytes) in &self.files {
            if let Some(parent) = relative.parent() {
                if !parent.as_os_str().is_empty() {
                    ensure_ordinary_dir_all(root, parent);
                }
            }
            // Fresh exclusive regular files, never hardlinks, symlinks, or overwrites.
            write_new_regular_file(&root.join(relative), bytes);
        }
    }
}

struct TestSqliteStateSeed {
    bytes: Vec<u8>,
    generation: u64,
    host_id_offset: usize,
}

fn test_sqlite_state_seed() -> &'static TestSqliteStateSeed {
    static SEED: std::sync::OnceLock<TestSqliteStateSeed> = std::sync::OnceLock::new();
    SEED.get_or_init(|| {
        let seed_root = TestTempRoot::create("termal-test-sqlite-seed");
        let seed_path = seed_root.path().join("termal.sqlite");
        let connection = open_sqlite_state_connection_unconfigured(&seed_path).unwrap();
        ensure_sqlite_state_schema_for_path(&connection, &seed_path).unwrap();
        let generation = metadata_unit_generation(&connection).unwrap();
        let seed_host_id = read_federation_host_identity(&connection).unwrap().host_id;
        assert_eq!(
            seed_host_id.len(),
            36,
            "seeded federation_host_id must be a canonical 36-byte UUID"
        );
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        drop(connection);
        assert!(
            !sqlite_sidecar_path(&seed_path, "-wal").exists(),
            "SQLite state seed must not leave an uncheckpointed -wal sidecar"
        );
        assert!(
            !sqlite_sidecar_path(&seed_path, "-shm").exists(),
            "SQLite state seed must not leave a -shm sidecar"
        );
        let bytes = fs::read(&seed_path).unwrap();
        let needle = seed_host_id.as_bytes();
        let mut offsets = bytes
            .windows(needle.len())
            .enumerate()
            .filter_map(|(index, window)| (window == needle).then_some(index));
        let host_id_offset = offsets
            .next()
            .expect("SQLite state seed must contain its federation_host_id bytes");
        assert!(
            offsets.next().is_none(),
            "SQLite state seed must contain federation_host_id at a single unindexed offset"
        );
        TestSqliteStateSeed {
            bytes,
            generation,
            host_id_offset,
        }
    })
}

#[test]
fn test_app_state_seeds_distinct_valid_federation_host_identities() {
    let first = test_app_state();
    let second = test_app_state();
    let inspect = |state: &AppState| -> FederationHostIdentity {
        let connection = open_sqlite_state_connection_unconfigured(&state.persistence_path)
            .expect("seeded test state database should open");
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("PRAGMA integrity_check should succeed");
        assert_eq!(integrity, "ok");
        read_federation_host_identity(&connection)
            .expect("seeded test state database should carry a valid federation identity")
    };
    let first_id = inspect(&first);
    let second_id = inspect(&second);
    assert_ne!(
        first_id.host_id, second_id.host_id,
        "independent test_app_state fixtures must not share a federation_host_id"
    );
    assert_eq!(first_id.host_generation, 1);
    assert_eq!(second_id.host_generation, 1);
}

fn init_git_document_test_repo(repo_root: &FsPath) {
    static SEED: std::sync::OnceLock<GitRepoSeed> = std::sync::OnceLock::new();
    let seed = SEED.get_or_init(|| {
        GitRepoSeed::capture(
            "git-document-test-repo-seed",
            |root| {
                run_git_test_command(root, &["init", "--quiet"]);
                run_git_test_command(root, &["config", "core.autocrlf", "false"]);
                run_git_test_command(root, &["config", "user.email", "termal@example.com"]);
                run_git_test_command(root, &["config", "user.name", "TermAl"]);
            },
            &[".git/HEAD", ".git/config", ".git/objects", ".git/refs"],
        )
    });
    seed.materialize(repo_root);
}

fn test_exit_success_child() -> Child {
    let mut child = if cfg!(windows) {
        Command::new("cmd").args(["/C", "exit 0"]).spawn().unwrap()
    } else {
        Command::new("sh").arg("-c").arg("exit 0").spawn().unwrap()
    };
    // Runtime-handle fixtures need a cached successful exit, not a live OS
    // process. Neither Child nor SharedChild reaps on Drop; waiting here also
    // covers fixtures discarded or unwound without exercising runtime cleanup.
    // Tests that require a live child retain phase_sync::ParkedProcess instead.
    assert!(
        child
            .wait()
            .expect("successful fixture child should exit")
            .success()
    );
    child
}

fn test_exited_shared_child() -> &'static Arc<SharedChild> {
    static EXITED: std::sync::OnceLock<Arc<SharedChild>> = std::sync::OnceLock::new();
    EXITED.get_or_init(|| {
        let process = Arc::new(SharedChild::new(test_exit_success_child()).unwrap());
        assert!(
            process
                .wait()
                .expect("shared exited fixture child should cache successful exit")
                .success()
        );
        process
    })
}

fn test_fresh_exited_shared_child() -> Arc<SharedChild> {
    Arc::new(SharedChild::new(test_exit_success_child()).unwrap())
}

static TEST_KILL_CHILD_PROCESS_FAILURE_MUTEX: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

struct TestKillChildProcessFailureGuard {
    _scope: std::sync::MutexGuard<'static, ()>,
}

impl Drop for TestKillChildProcessFailureGuard {
    fn drop(&mut self) {
        set_test_kill_child_process_failure(None, None);
    }
}

fn force_test_kill_child_process_failure(
    process: &Arc<SharedChild>,
    label: &str,
) -> TestKillChildProcessFailureGuard {
    assert!(
        !Arc::ptr_eq(process, test_exited_shared_child()),
        "forced kill failure must target a dedicated process handle, never the shared exited handle"
    );
    let scope = TEST_KILL_CHILD_PROCESS_FAILURE_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set_test_kill_child_process_failure(Some(label), Some(process));
    TestKillChildProcessFailureGuard { _scope: scope }
}

fn force_test_kill_child_process_failure_once(
    process: &Arc<SharedChild>,
    label: &str,
) -> TestKillChildProcessFailureGuard {
    assert!(
        !Arc::ptr_eq(process, test_exited_shared_child()),
        "forced kill failure must target a dedicated process handle, never the shared exited handle"
    );
    let scope = TEST_KILL_CHILD_PROCESS_FAILURE_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set_test_kill_child_process_failure_count(label, process, 1);
    TestKillChildProcessFailureGuard { _scope: scope }
}

fn test_codex_runtime_handle(
    runtime_id: &str,
) -> (CodexRuntimeHandle, mpsc::Receiver<CodexRuntimeCommand>) {
    test_codex_runtime_handle_with_process(runtime_id, test_exited_shared_child().clone())
}

fn test_codex_runtime_handle_with_process(
    runtime_id: &str,
    process: Arc<SharedChild>,
) -> (CodexRuntimeHandle, mpsc::Receiver<CodexRuntimeCommand>) {
    let (input_tx, input_rx) = mpsc::channel();

    (
        CodexRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx,
            process,
            shared_session: None,
        },
        input_rx,
    )
}

fn test_claude_runtime_handle(
    runtime_id: &str,
) -> (ClaudeRuntimeHandle, mpsc::Receiver<ClaudeRuntimeCommand>) {
    let (input_tx, input_rx) = mpsc::channel();

    (
        ClaudeRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx,
            #[cfg(windows)]
            process_tree: None,
            process: test_exited_shared_child().clone(),
        },
        input_rx,
    )
}

fn test_acp_runtime_handle(
    agent: AcpAgent,
    runtime_id: &str,
) -> (AcpRuntimeHandle, mpsc::Receiver<AcpRuntimeCommand>) {
    test_acp_runtime_handle_with_process(agent, runtime_id, test_exited_shared_child().clone())
}

fn test_acp_runtime_handle_with_process(
    agent: AcpAgent,
    runtime_id: &str,
    process: Arc<SharedChild>,
) -> (AcpRuntimeHandle, mpsc::Receiver<AcpRuntimeCommand>) {
    let (input_tx, input_rx) = mpsc::channel();

    (
        AcpRuntimeHandle {
            agent,
            runtime_id: runtime_id.to_owned(),
            input_tx,
            #[cfg(windows)]
            process_tree: None,
            process,
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        },
        input_rx,
    )
}

#[derive(Clone, Default)]
struct SharedBufferWriter {
    buffer: Arc<Mutex<Vec<u8>>>,
}

impl SharedBufferWriter {
    fn contents(&self) -> String {
        String::from_utf8(
            self.buffer
                .lock()
                .expect("shared writer mutex poisoned")
                .clone(),
        )
        .expect("shared writer buffer should stay UTF-8")
    }
}

impl std::io::Write for SharedBufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.buffer
            .lock()
            .expect("shared writer mutex poisoned")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn shared_codex_watched_writer_clears_activity_after_successful_write() {
    let activity: SharedCodexStdinActivityState = Arc::new(Mutex::new(None));
    let mut writer = SharedCodexWatchedWriter::new(SharedBufferWriter::default(), activity.clone());

    write_codex_json_rpc_message(&mut writer, &json_rpc_notification_message("initialized"))
        .expect("tracked shared Codex writer should write successfully");

    assert!(
        activity
            .lock()
            .expect("shared Codex stdin activity mutex poisoned")
            .is_none()
    );
}

fn take_pending_acp_request(
    pending_requests: &AcpPendingRequestMap,
) -> (
    String,
    std::sync::mpsc::Sender<std::result::Result<Value, AcpResponseError>>,
) {
    let publication = phase_sync::PollGuard::new();
    loop {
        if let Some(request) = {
            let mut locked = pending_requests
                .lock()
                .expect("ACP pending requests mutex poisoned");
            let request_id = locked.keys().next().cloned();
            request_id.and_then(|request_id| {
                locked
                    .remove(&request_id)
                    .map(|responder| (request_id, responder.sender))
            })
        } {
            return request;
        }
        publication.wait("ACP pending request publication");
    }
}

fn expected_codex_shell_environment_set(
    config: &Value,
    session_id: &str,
) -> serde_json::Map<String, Value> {
    let engram_env = config["mcp_servers"][ENGRAM_MCP_SERVER_NAME]["env"]
        .as_object()
        .expect("Engram MCP environment should be an object");
    assert_eq!(
        engram_env.len(),
        ENGRAM_AGENT_PROCESS_ENV_NAMES.len(),
        "Engram MCP environment must contain exactly its four owned names"
    );
    for name in ENGRAM_AGENT_PROCESS_ENV_NAMES {
        assert!(
            engram_env.contains_key(name),
            "Engram MCP environment must contain `{name}`"
        );
    }

    let termal_server = &config["mcp_servers"][TERMAL_DELEGATION_MCP_SERVER_NAME];
    let termal_args = termal_server["args"]
        .as_array()
        .expect("TermAl delegation arguments should be an array");
    let argument_after = |flag: &str| {
        termal_args
            .windows(2)
            .find(|pair| pair[0] == flag)
            .and_then(|pair| pair[1].as_str())
            .unwrap_or_else(|| panic!("TermAl delegation arguments should contain `{flag}`"))
    };

    let mut expected = engram_env.clone();
    expected.insert(
        TERMAL_SESSION_ID_ENV.to_owned(),
        Value::String(session_id.to_owned()),
    );
    expected.insert(
        TERMAL_BASE_URL_ENV.to_owned(),
        Value::String(argument_after("--base-url").to_owned()),
    );
    expected.insert(TERMAL_CLI_ENV.to_owned(), termal_server["command"].clone());
    assert_eq!(
        expected.len(),
        ENGRAM_AGENT_PROCESS_ENV_NAMES.len() + TERMAL_AGENT_PROCESS_ENV_NAMES.len(),
        "Codex shell policy should expect exactly the seven TermAl-owned names"
    );
    expected
}

fn take_pending_codex_request(
    pending_requests: &CodexPendingRequestMap,
) -> (
    String,
    std::sync::mpsc::Sender<std::result::Result<Value, CodexResponseError>>,
) {
    let publication = phase_sync::PollGuard::new();
    loop {
        if let Some(request) = {
            let mut locked = pending_requests
                .lock()
                .expect("Codex pending requests mutex poisoned");
            let request_id = locked.keys().next().cloned();
            request_id.and_then(|request_id| {
                locked
                    .remove(&request_id)
                    .map(|sender| (request_id, sender))
            })
        } {
            return request;
        }
        publication.wait("Codex pending request publication");
    }
}
fn cursor_permission_request(request_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/request_permission",
        "params": {
            "toolName": "edit_file",
            "description": "Edit src/main.rs",
            "options": [
                { "optionId": "allow-once", "kind": "allow_once", "name": "Allow once" },
                { "optionId": "allow-always", "kind": "allow_always", "name": "Always allow" },
                { "optionId": "reject-once", "kind": "reject_once", "name": "Reject" }
            ]
        }
    })
}

/// Opt-in single-wire fixtures test lifecycle/protocol behavior, not profile
/// isolation. Install their script explicitly in all homes, including when
/// replacing/clearing it. Profile witnesses install distinct scripts instead.
fn install_single_wire_codex_fixture(state: &AppState, runtime: Option<SharedCodexRuntime>) {
    for profile in SharedCodexProfile::ALL {
        *state
            .shared_codex_runtime_slot(profile)
            .lock()
            .expect("shared Codex fixture mutex poisoned") = runtime.clone();
    }
}

fn test_shared_codex_runtime(
    runtime_id: &str,
) -> (
    SharedCodexRuntime,
    mpsc::Receiver<CodexRuntimeCommand>,
    Arc<SharedChild>,
) {
    test_shared_codex_runtime_with_process(runtime_id, test_exited_shared_child().clone())
}

fn test_shared_codex_runtime_with_process(
    runtime_id: &str,
    process: Arc<SharedChild>,
) -> (
    SharedCodexRuntime,
    mpsc::Receiver<CodexRuntimeCommand>,
    Arc<SharedChild>,
) {
    let (input_tx, input_rx) = mpsc::channel();
    let runtime = SharedCodexRuntime {
        runtime_id: runtime_id.to_owned(),
        input_tx,
        process: process.clone(),
        sessions: SharedCodexSessions::new(),
        thread_sessions: Arc::new(Mutex::new(HashMap::new())),
        // Fresh stamp = "the app-server spoke just now". Timeout tests that
        // need a silent (wedge-shaped) server pass a `response_timeout` the
        // elapsed time cannot undercut instead of back-dating this Instant.
        stdout_activity: Arc::new(Mutex::new(std::time::Instant::now())),
        owner: None,
    };
    (runtime, input_rx, process)
}

/// A pending run wait of `session_id` on one run, for tests that seed state
/// directly (docs/features/test-runs.md, run waits).
fn test_run_wait_record(id: &str, session_id: &str) -> TestRunWaitRecord {
    TestRunWaitRecord {
        id: id.to_owned(),
        session_id: session_id.to_owned(),
        run_ids: vec!["test-seeded".to_owned()],
        mode: DelegationWaitMode::All,
        created_at: stamp_now(),
        title: None,
        runs: vec![TestRunWaitRunLabel {
            observation: None,
            remote: None,
            run_id: "test-seeded".to_owned(),
            run_dir: "/repo/.git/review-runs/test-seeded".to_owned(),
            preset: TestRunPreset::Full,
            worktree: "/repo".to_owned(),
            owner_session_id: None,
            started_at: None,
            request_identity: None,
            locator_identity: None,
            registration_backed: false,
            registration_progress: TestRunWaitRegistrationProgress::default(),
        }],
    }
}

async fn request_json<T: for<'de> Deserialize<'de>>(
    app: &Router,
    request: Request<Body>,
) -> (StatusCode, T) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request should complete");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should read");
    let parsed = serde_json::from_slice(&body).unwrap_or_else(|err| {
        panic!(
            "response body should be valid JSON (status {status}, body {:?}): {err}",
            String::from_utf8_lossy(&body)
        )
    });
    (status, parsed)
}

async fn request_response(app: &Router, request: Request<Body>) -> axum::response::Response {
    app.clone()
        .oneshot(request)
        .await
        .expect("request should complete")
}
async fn next_sse_event<S>(stream: &mut std::pin::Pin<Box<S>>) -> String
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    next_sse_event_with_timeout(stream, crate::TEST_PHASE_DEADLOCK_GUARD).await
}

async fn next_sse_event_with_timeout<S>(
    stream: &mut std::pin::Pin<Box<S>>,
    limit: Duration,
) -> String
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    read_sse_event(stream, limit, true).await
}

/// Like `next_sse_event`, but returns `/api/events` heartbeat frames instead of
/// skipping them, for tests of the heartbeat itself.
async fn next_sse_event_including_heartbeats<S>(stream: &mut std::pin::Pin<Box<S>>) -> String
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    read_sse_event(stream, crate::TEST_PHASE_DEADLOCK_GUARD, false).await
}

async fn read_sse_event<S>(
    stream: &mut std::pin::Pin<Box<S>>,
    limit: Duration,
    skip_heartbeats: bool,
) -> String
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    tokio::time::timeout(limit, async {
        let mut event = String::new();
        loop {
            let chunk = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx))
                .await
                .expect("SSE chunk should arrive")
                .expect("SSE chunk should stream cleanly");
            event.push_str(
                std::str::from_utf8(chunk.as_ref()).expect("SSE chunk should be valid UTF-8"),
            );
            while let Some((boundary, separator_len)) = event
                .find("\n\n")
                .map(|offset| (offset, 2))
                .into_iter()
                .chain(event.find("\r\n\r\n").map(|offset| (offset, 4)))
                .min_by_key(|(offset, _)| *offset)
            {
                let frame_end = boundary + separator_len;
                if event[..boundary].lines().all(|line| line.starts_with(':')) {
                    // A legal keep-alive is not an application event. Remove
                    // only this complete frame, retaining any following bytes.
                    event.drain(..frame_end);
                    continue;
                }
                if skip_heartbeats
                    && event[..boundary]
                        .lines()
                        .any(|line| line.trim_end_matches('\r') == "event: heartbeat")
                {
                    // A liveness heartbeat can arrive between any two
                    // application events when a test stalls past its
                    // interval; it carries no state, so skip it like a
                    // keep-alive.
                    event.drain(..frame_end);
                    continue;
                }
                // Axum's in-process body yields one application event per
                // frame. Fail explicitly if a different transport coalesces
                // events: this stateless helper cannot retain a second event
                // for the next call and must never silently discard it.
                assert_eq!(
                    frame_end,
                    event.len(),
                    "SSE test reader requires one application event per body frame"
                );
                return event;
            }
        }
    })
    .await
    .expect("SSE event should arrive before timeout")
}
fn parse_sse_event(raw: &str) -> (String, String) {
    let mut event_name = None;
    let mut data_lines = Vec::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("event: ") {
            event_name = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("data: ") {
            data_lines.push(value.to_owned());
        }
    }
    (
        event_name.expect("SSE event should include a name"),
        data_lines.join("\n"),
    )
}

async fn expect_sse_stream_end<S>(stream: &mut std::pin::Pin<Box<S>>, context: &str)
where
    S: futures_core::Stream<Item = Result<axum::body::Bytes, axum::Error>>,
{
    let next = tokio::time::timeout(crate::TEST_PHASE_DEADLOCK_GUARD, async {
        std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
    })
    .await
    .unwrap_or_else(|_| panic!("{context}: SSE stream did not end before timeout"));
    if let Some(item) = next {
        let bytes = item.unwrap_or_else(|err| panic!("{context}: SSE stream errored: {err}"));
        panic!(
            "{context}: expected SSE stream to end, got chunk {:?}",
            String::from_utf8_lossy(bytes.as_ref())
        );
    }
}

async fn collect_sse_events(response: axum::response::Response) -> Vec<(String, String)> {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("SSE response body should drain");
    let raw = std::str::from_utf8(&body).expect("SSE response should be UTF-8");
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .split("\n\n")
        .filter(|frame| frame.lines().any(|line| line.starts_with("event: ")))
        .map(parse_sse_event)
        .collect()
}

// Tests that the timeout helper returns an already-cached exit status even at
// a zero deadline. Waiting for completion before starting the deadline keeps
// this assertion independent of host scheduler latency.
#[test]
fn wait_for_shared_child_exit_timeout_returns_cached_status_for_completed_process() {
    let child = test_exit_success_child();
    let process = Arc::new(SharedChild::new(child).unwrap());
    let completed_status = process.wait().expect("test child should exit");

    let status = wait_for_shared_child_exit_timeout(&process, Duration::ZERO, "test child")
        .unwrap()
        .expect("completed process should return its cached status");

    assert!(status.success());
    assert_eq!(status.code(), completed_status.code());
}

#[test]
fn wait_for_terminal_command_status_with_timeout_returns_cached_status() {
    let child = test_exit_success_child();
    let process = Arc::new(SharedChild::new(child).unwrap());
    let completed_status = process.wait().expect("test child should exit");

    let (status, cancelled) =
        wait_for_terminal_command_status(&process, Some(Duration::ZERO), None).unwrap();

    assert!(!cancelled);
    assert_eq!(
        status
            .expect("completed process should return its cached status")
            .code(),
        completed_status.code()
    );
}

// Tests that wait for shared child exit timeout returns none for running process.
#[test]
fn wait_for_shared_child_exit_timeout_returns_none_for_running_process() {
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();

    let status =
        wait_for_shared_child_exit_timeout(&process, Duration::from_millis(10), "test child")
            .unwrap();

    assert!(status.is_none());
    process.kill().unwrap();
    process.wait().unwrap();
}

#[test]
fn wait_for_terminal_command_status_returns_status_without_cancellation_delay() {
    let child = test_exit_success_child();
    let process = Arc::new(SharedChild::new(child).unwrap());
    let cancellation = AtomicBool::new(false);

    let (status, cancelled) =
        wait_for_terminal_command_status(&process, None, Some(&cancellation)).unwrap();

    assert!(!cancelled);
    assert!(
        status
            .expect("completed process should return a status")
            .success(),
        "completed process should be successful"
    );
}

#[test]
fn wait_for_terminal_command_status_observes_mid_wait_cancellation() {
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();
    let cancellation = Arc::new(AtomicBool::new(false));
    let waiter_process = process.clone();
    let waiter_cancellation = cancellation.clone();
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<
        Result<(Option<std::process::ExitStatus>, bool), ApiError>,
    >(1);
    let waiter = std::thread::spawn(move || {
        let result =
            wait_for_terminal_command_status(&waiter_process, None, Some(&waiter_cancellation));
        let _ = done_tx.send(result);
    });

    // Pacing encourages the mid-wait path; a late waiter must still observe
    // cancellation immediately, so this delay is not a completion deadline.
    std::thread::sleep(Duration::from_millis(20));
    cancellation.store(true, Ordering::SeqCst);

    let (status, cancelled) = recv_within_guard(&done_rx, "waiter should observe cancellation")
        .expect("waiter should observe cancellation")
        .expect("waiter should not error");
    assert!(status.is_none());
    assert!(cancelled);

    process.kill().unwrap();
    process.wait().unwrap();
    waiter.join().unwrap();
}

#[test]
fn terminal_command_sse_stream_drop_cancels_before_first_poll() {
    let cancellation = Arc::new(AtomicBool::new(false));
    let (_event_tx, event_rx) = tokio::sync::mpsc::channel::<TerminalCommandStreamEvent>(
        TERMINAL_STREAM_EVENT_QUEUE_CAPACITY,
    );
    let stream = TerminalCommandSseStream {
        event_rx,
        _cancel_on_drop: TerminalStreamCancelGuard {
            cancellation: cancellation.clone(),
        },
    };

    assert!(!cancellation.load(Ordering::SeqCst));
    drop(stream);
    assert!(cancellation.load(Ordering::SeqCst));
}

#[tokio::test]
async fn spawn_terminal_stream_worker_reports_panics_as_error_events() {
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TerminalCommandStreamEvent>(
        TERMINAL_STREAM_EVENT_QUEUE_CAPACITY,
    );

    spawn_terminal_stream_worker(event_tx, async {
        panic!("synthetic terminal stream worker panic");
    });

    let event = tokio::time::timeout(crate::TEST_PHASE_DEADLOCK_GUARD, event_rx.recv())
        .await
        .expect("panic recovery should emit an event")
        .expect("panic recovery should keep the event channel open for the error");
    match event {
        TerminalCommandStreamEvent::Error { error, status, .. } => {
            assert_eq!(error, "terminal stream task panicked");
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR.as_u16());
        }
        _ => panic!("expected terminal stream worker panic to emit an error event"),
    }

    let channel_closed = tokio::time::timeout(crate::TEST_PHASE_DEADLOCK_GUARD, event_rx.recv())
        .await
        .expect("panic recovery sender should be dropped after reporting the error");
    assert!(
        channel_closed.is_none(),
        "panic recovery should report exactly one terminal stream event"
    );
}

// Tests that shutdown REPL Codex process forces running process after timeout.
#[test]
fn shutdown_repl_codex_process_forces_running_process_after_timeout() {
    let process_owner = phase_sync::ParkedProcess::spawn();
    let process = process_owner.process.clone();

    let (status, forced_shutdown) = shutdown_repl_codex_process(&process).unwrap();

    assert!(forced_shutdown);
    assert!(!status.success());
}

// Tests that shared Codex global notices update Codex state.
#[test]
fn shared_codex_global_notices_update_codex_state() {
    let state = test_app_state();
    let (runtime, _input_rx, _process) = test_shared_codex_runtime("shared-codex-global-notices");
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));

    let config_warning = json!({
        "method": "configWarning",
        "params": {
            "message": "Codex is using fallback sandbox defaults.",
            "code": "sandbox_fallback"
        }
    });
    let deprecation_notice = json!({
        "method": "deprecationNotice",
        "params": {
            "title": "Legacy model alias",
            "detail": "`gpt-4` will be removed soon.",
            "code": "legacy_model_alias"
        }
    });

    handle_shared_codex_app_server_message(
        &config_warning,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();
    handle_shared_codex_app_server_message(
        &config_warning,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();
    handle_shared_codex_app_server_message(
        &deprecation_notice,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();

    let codex = state.full_snapshot().codex;
    assert_eq!(codex.notices.len(), 2);
    assert!(matches!(
        codex.notices.first(),
        Some(CodexNotice {
            kind: CodexNoticeKind::DeprecationNotice,
            level: CodexNoticeLevel::Info,
            title,
            detail,
            code,
            ..
        }) if title == "Legacy model alias"
            && detail == "`gpt-4` will be removed soon."
            && code.as_deref() == Some("legacy_model_alias")
    ));
    assert!(matches!(
        codex.notices.get(1),
        Some(CodexNotice {
            kind: CodexNoticeKind::ConfigWarning,
            level: CodexNoticeLevel::Warning,
            title,
            detail,
            code,
            ..
        }) if title == "Config warning"
            && detail == "Codex is using fallback sandbox defaults."
            && code.as_deref() == Some("sandbox_fallback")
    ));
}

// Tests that Codex global notices are capped in most-recent-first order.
#[test]
fn codex_notice_cap_retains_most_recent_notices() {
    let state = test_app_state();

    for index in 0..7 {
        state
            .note_codex_notice(CodexNotice {
                kind: CodexNoticeKind::RuntimeNotice,
                level: CodexNoticeLevel::Info,
                title: format!("Runtime notice {index}"),
                detail: format!("Runtime detail {index}"),
                timestamp: format!("2026-04-26T00:00:0{index}Z"),
                code: Some(format!("runtime-notice-{index}")),
            })
            .expect("notice should be recorded");
    }

    let notices = state.full_snapshot().codex.notices;
    assert_eq!(CODEX_NOTICE_CAP, 5);
    assert_eq!(notices.len(), CODEX_NOTICE_CAP);
    assert_eq!(
        notices
            .iter()
            .map(|notice| notice.title.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Runtime notice 6",
            "Runtime notice 5",
            "Runtime notice 4",
            "Runtime notice 3",
            "Runtime notice 2",
        ]
    );

    state
        .note_codex_notice(CodexNotice {
            kind: CodexNoticeKind::RuntimeNotice,
            level: CodexNoticeLevel::Info,
            title: "Runtime notice 4".to_string(),
            detail: "Runtime detail 4".to_string(),
            timestamp: "2026-04-26T00:00:09Z".to_string(),
            code: Some("runtime-notice-4".to_string()),
        })
        .expect("duplicate notice should be promoted");

    let notices = state.full_snapshot().codex.notices;
    assert_eq!(notices.len(), CODEX_NOTICE_CAP);
    assert_eq!(
        notices
            .iter()
            .map(|notice| notice.title.as_str())
            .collect::<Vec<_>>(),
        vec![
            "Runtime notice 4",
            "Runtime notice 6",
            "Runtime notice 5",
            "Runtime notice 3",
            "Runtime notice 2",
        ]
    );
    assert_eq!(notices[0].timestamp, "2026-04-26T00:00:09Z");
}

// Tests that shared Codex rate-limit updates use a narrow delta rather
// than publishing a full state snapshot with every transcript attached.
#[test]
fn shared_codex_rate_limits_publish_codex_delta_without_full_state_snapshot() {
    let state = test_app_state();
    let mut state_events = state.subscribe_events();
    let mut delta_events = state.subscribe_delta_events();
    let (runtime, _input_rx, _process) = test_shared_codex_runtime("shared-codex-rate-limits");
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));

    let rate_limit_update = json!({
        "method": "account/rateLimits/updated",
        "params": {
            "rateLimits": {
                "planType": "pro",
                "primary": {
                    "resetsAt": 12345,
                    "usedPercent": 42,
                    "windowDurationMins": 300
                }
            }
        }
    });

    handle_shared_codex_app_server_message(
        &rate_limit_update,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();

    assert!(matches!(
        state_events.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    let payload = delta_events
        .try_recv()
        .expect("Codex rate-limit update should publish a delta");
    let delta: DeltaEvent = serde_json::from_str(&payload).expect("delta should decode");
    match delta {
        DeltaEvent::CodexUpdated { revision, codex } => {
            assert_eq!(revision, state.full_snapshot().revision);
            assert_eq!(
                codex
                    .rate_limits
                    .as_ref()
                    .and_then(|rate_limits| rate_limits.plan_type.as_deref()),
                Some("pro")
            );
            assert_eq!(
                codex
                    .rate_limits
                    .as_ref()
                    .and_then(|rate_limits| rate_limits.primary.as_ref())
                    .and_then(|primary| primary.used_percent),
                Some(42)
            );
        }
        _ => panic!("expected CodexUpdated delta"),
    }
}

// Tests that shared Codex threadless runtime notice is recorded.
#[test]
fn shared_codex_threadless_runtime_notice_is_recorded() {
    let state = test_app_state();
    let (runtime, _input_rx, _process) = test_shared_codex_runtime("shared-codex-runtime-notice");
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let runtime_notice = json!({
        "method": "authRequired",
        "params": {
            "message": "Sign in again before continuing.",
            "code": "auth_required",
            "level": "warning"
        }
    });

    handle_shared_codex_app_server_message(
        &runtime_notice,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();

    let codex = state.full_snapshot().codex;
    assert!(matches!(
        codex.notices.first(),
        Some(CodexNotice {
            kind: CodexNoticeKind::RuntimeNotice,
            level: CodexNoticeLevel::Warning,
            title,
            detail,
            code,
            ..
        }) if title == "Codex notice: authRequired"
            && detail == "Sign in again before continuing."
            && code.as_deref() == Some("auth_required")
    ));
}

// Tests that shared Codex agent message event uses conversation ID for session routing.
#[test]
fn shared_codex_agent_message_event_uses_conversation_id_for_session_routing() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);
    let (runtime, _input_rx, process) = test_shared_codex_runtime("shared-codex-agent-final");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("Codex session should exist");
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: session_id.clone(),
            }),
        });
        inner.sessions[index].session.status = SessionStatus::Active;
    }

    runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .insert(
            session_id.clone(),
            SharedCodexSessionState {
                thread_id: Some("conversation-123".to_owned()),
                ..SharedCodexSessionState::default()
            },
        );
    runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert("conversation-123".to_owned(), session_id.clone());

    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let turn_started = json!({
        "method": "turn/started",
        "params": {
            "threadId": "conversation-123",
            "turn": {
                "id": "turn-123"
            }
        }
    });
    let message = json!({
        "method": "item/completed",
        "params": {
            "threadId": "conversation-123",
            "turnId": "turn-123",
            "item": {
                "id": "msg-final",
                "type": "agentMessage",
                "text": "Final shared Codex answer."
            }
        }
    });

    handle_shared_codex_app_server_message(
        &turn_started,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();
    handle_shared_codex_app_server_message(
        &message,
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &mpsc::channel::<CodexRuntimeCommand>().0,
    )
    .unwrap();

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("updated session should be present");

    assert!(matches!(
        session.messages.last(),
        Some(Message::Text { text, .. }) if text == "Final shared Codex answer."
    ));
}

// Tests that subagent results append after existing assistant text.
#[test]
fn subagent_results_append_after_existing_assistant_text() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);

    state
        .push_message(
            &session_id,
            Message::Text {
                attachments: Vec::new(),
                id: "assistant-1".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "Final answer".to_owned(),
                expanded_text: None,
                source: None,
            },
        )
        .unwrap();
    state
        .push_message(
            &session_id,
            Message::SubagentResult {
                id: "subagent-1".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Subagent completed".to_owned(),
                summary: "Hidden thinking".to_owned(),
                conversation_id: None,
                turn_id: None,
            },
        )
        .unwrap();

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("session should be present");

    assert!(matches!(
        session.messages.first(),
        Some(Message::Text { text, .. }) if text == "Final answer"
    ));
    assert!(matches!(
        session.messages.last(),
        Some(Message::SubagentResult { .. })
    ));
}

// Tests that canonicalizes session model updates from live model labels.
#[test]
fn canonicalizes_session_model_updates_from_live_model_labels() {
    let state = test_app_state();

    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Codex),
            name: Some("Codex Canonical".to_owned()),
            workdir: Some(state.default_workdir.clone()),
            project_id: None,
            model: Some("gpt-5.4".to_owned()),
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: None,
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .unwrap();

    state
        .sync_session_model_options(
            &created.session_id,
            None,
            vec![SessionModelOption::plain("GPT-5.4", "gpt-5.4")],
        )
        .unwrap();

    let updated = state
        .update_session_settings(
            &created.session_id,
            UpdateSessionSettingsRequest {
                kimi_effort: None,
                gemini_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: None,
                role: None,
                model: Some("GPT-5.4".to_owned()),
                sandbox_mode: None,
                approval_policy: None,
                reasoning_effort: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
                opencode_effort: None,
                opencode_mode: None,
                codex_fast_mode: None,
            },
        )
        .unwrap();

    let session = updated
        .sessions
        .iter()
        .find(|session| session.id == created.session_id)
        .expect("updated Codex session should be present");
    assert_eq!(session.model, "gpt-5.4");
}

// Tests that revisions increase for visible state changes.
#[test]
fn revisions_increase_for_visible_state_changes() {
    let state = test_app_state();

    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Codex),
            name: Some("Revision Test".to_owned()),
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
    assert_eq!(created.revision, 1);

    let updated = state
        .update_session_settings(
            &created.session_id,
            UpdateSessionSettingsRequest {
                kimi_effort: None,
                gemini_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: None,
                role: None,
                model: None,
                sandbox_mode: Some(CodexSandboxMode::ReadOnly),
                approval_policy: None,
                reasoning_effort: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
                opencode_effort: None,
                opencode_mode: None,
                codex_fast_mode: None,
            },
        )
        .unwrap();
    assert_eq!(updated.revision, 2);

    let renamed = state
        .update_session_settings(
            &created.session_id,
            UpdateSessionSettingsRequest {
                kimi_effort: None,
                gemini_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: Some("Revision Test Renamed".to_owned()),
                role: None,
                model: None,
                sandbox_mode: None,
                approval_policy: None,
                reasoning_effort: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
                opencode_effort: None,
                opencode_mode: None,
                codex_fast_mode: None,
            },
        )
        .unwrap();
    assert_eq!(renamed.revision, 3);
}

// Tests that renames sessions via settings updates.
#[test]
fn renames_sessions_via_settings_updates() {
    let state = test_app_state();

    let created = state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            opencode_approval_mode: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            agent: Some(Agent::Codex),
            name: Some("Old Name".to_owned()),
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

    let updated = state
        .update_session_settings(
            &created.session_id,
            UpdateSessionSettingsRequest {
                kimi_effort: None,
                gemini_effort: None,
                opencode_approval_mode: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                name: Some("New Name".to_owned()),
                role: None,
                model: None,
                sandbox_mode: None,
                approval_policy: None,
                reasoning_effort: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
                opencode_effort: None,
                opencode_mode: None,
                codex_fast_mode: None,
            },
        )
        .unwrap();

    let renamed = updated
        .sessions
        .iter()
        .find(|session| session.id == created.session_id)
        .expect("renamed session should be present");
    assert_eq!(renamed.name, "New Name");
}

// Tests that the monotonic mutation counter advances exactly once per
// `next_mutation_stamp` call and never decreases. The persist thread's
// delta logic depends on stamps being strictly monotonic within a
// process lifetime; a regression that skipped, repeated, or rolled back
// a stamp would either re-write sessions needlessly or silently skip
// writes.
#[test]
fn state_inner_next_mutation_stamp_is_strictly_monotonic() {
    let mut inner = StateInner::new();
    assert_eq!(inner.last_mutation_stamp, 0);

    let first = inner.next_mutation_stamp();
    let second = inner.next_mutation_stamp();
    let third = inner.next_mutation_stamp();

    assert_eq!(first, 1);
    assert_eq!(second, 2);
    assert_eq!(third, 3);
    assert_eq!(inner.last_mutation_stamp, 3);
}

// Tests that `session_mut` / `session_mut_by_index` / `stamp_session_at_index`
// all bump the monotonic counter and stamp the targeted session record,
// so any routing of mutations through these helpers causes the
// persist thread to see the session as dirty on the next tick.
#[test]
fn state_inner_session_mut_helpers_stamp_the_record() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let initial_stamp = inner
        .find_session_index(&session_id)
        .map(|index| inner.sessions[index].mutation_stamp)
        .expect("session should exist");
    let initial_counter = inner.last_mutation_stamp;

    {
        let record = inner
            .session_mut(&session_id)
            .expect("session_mut should find the session");
        assert!(record.mutation_stamp > initial_stamp);
        assert_eq!(record.mutation_stamp, initial_counter + 1);
    }
    let after_session_mut_counter = inner.last_mutation_stamp;
    assert_eq!(after_session_mut_counter, initial_counter + 1);

    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    {
        let record = inner
            .session_mut_by_index(index)
            .expect("session_mut_by_index should succeed");
        assert_eq!(record.mutation_stamp, after_session_mut_counter + 1);
    }
    let after_indexed_counter = inner.last_mutation_stamp;
    assert_eq!(after_indexed_counter, after_session_mut_counter + 1);

    let stamped = inner
        .stamp_session_at_index(index)
        .expect("stamp_session_at_index should succeed");
    assert_eq!(stamped, after_indexed_counter + 1);
    assert_eq!(inner.sessions[index].mutation_stamp, stamped);
    assert_eq!(inner.last_mutation_stamp, stamped);

    // Out-of-bounds misses must NOT advance `last_mutation_stamp`.
    // Advancing the counter without a matching record would break the
    // invariant "stamp implies an actual mutation" — the global
    // watermark gap would grow by one per miss and the persist thread's
    // watermark math would still work by luck alone. Pin the reorder
    // fix that guards against the leak.
    let counter_before_miss = inner.last_mutation_stamp;
    let oob_index = inner.sessions.len() + 100;

    assert!(inner.session_mut_by_index(oob_index).is_none());
    assert_eq!(
        inner.last_mutation_stamp, counter_before_miss,
        "session_mut_by_index miss must not burn a mutation stamp"
    );

    assert!(inner.stamp_session_at_index(oob_index).is_none());
    assert_eq!(
        inner.last_mutation_stamp, counter_before_miss,
        "stamp_session_at_index miss must not burn a mutation stamp"
    );

    assert!(inner.session_mut("nonexistent-session").is_none());
    assert_eq!(
        inner.last_mutation_stamp, counter_before_miss,
        "session_mut miss must not burn a mutation stamp (by-id variant \
         has always short-circuited via find_session_index)"
    );

    // Valid mutations must still stamp the record after all three misses.
    let post_miss_stamped = inner
        .stamp_session_at_index(index)
        .expect("post-miss stamp_session_at_index should still succeed");
    assert_eq!(post_miss_stamped, counter_before_miss + 1);
    assert_eq!(inner.sessions[index].mutation_stamp, post_miss_stamped);
}

// Tests that `record_removed_session` collects non-empty session ids for
// the persist thread to drain, and ignores empty ids so a misuse does
// not generate useless `DELETE WHERE id = ''` statements.
#[test]
fn state_inner_record_removed_session_accumulates_ids() {
    let mut inner = StateInner::new();
    assert!(inner.removed_session_ids.is_empty());

    inner.record_removed_session("session-1".to_owned());
    inner.record_removed_session("session-2".to_owned());
    inner.record_removed_session(String::new());
    inner.record_removed_session("session-3".to_owned());

    assert_eq!(
        inner.removed_session_ids,
        vec![
            "session-1".to_owned(),
            "session-2".to_owned(),
            "session-3".to_owned(),
        ],
    );
}
// Tests that normalize Git repo relative path rejects parent traversal components.
#[test]
fn normalize_git_repo_relative_path_rejects_parent_traversal_components() {
    let error = normalize_git_repo_relative_path("../../etc/passwd")
        .expect_err("parent traversal should be rejected");

    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.message,
        "git file path cannot contain parent-directory traversal"
    );
}

// Tests that normalize Git repo relative path rejects rooted paths.
#[test]
fn normalize_git_repo_relative_path_rejects_rooted_paths() {
    for path in ["/etc/passwd.md", r"\etc\passwd.md"] {
        let error =
            normalize_git_repo_relative_path(path).expect_err("rooted paths should be rejected");

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error.message,
            "git file actions require repository-relative paths"
        );
    }

    assert_eq!(
        normalize_git_repo_relative_path("./foo.md").unwrap(),
        "./foo.md"
    );
}

// Tests that normalize Git repo relative path rejects drive-prefixed Windows paths.
#[cfg(windows)]
#[test]
fn normalize_git_repo_relative_path_rejects_windows_prefix_paths() {
    for path in [
        r"C:\Windows\System32\drivers\etc\hosts",
        r"C:foo.md",
        r"\\server\share\file.md",
        r"\\?\C:\Windows\System32\drivers\etc\hosts",
        r"\\.\COM1",
    ] {
        let error = normalize_git_repo_relative_path(path)
            .expect_err("drive-prefixed paths should be rejected");

        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error.message,
            "git file actions require repository-relative paths"
        );
    }
}

// Tests that macOS private firmlink targets are normalized for UI-facing paths.
#[cfg(target_os = "macos")]
#[test]
fn normalize_user_facing_path_rewrites_macos_private_firmlinks() {
    for (private_path, public_path) in [
        ("/private/etc", "/etc"),
        ("/private/etc/hosts", "/etc/hosts"),
        ("/private/tmp", "/tmp"),
        ("/private/tmp/termal", "/tmp/termal"),
        ("/private/var", "/var"),
        ("/private/var/folders", "/var/folders"),
    ] {
        assert_eq!(
            normalize_user_facing_path(FsPath::new(private_path)),
            PathBuf::from(public_path)
        );
    }
}

// Tests that read directory accepts project ID without session.
#[tokio::test]
async fn read_directory_accepts_project_id_without_session() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-fs-read");
    let src_dir = root.join("src");
    let file_path = src_dir.join("main.rs");

    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        &file_path,
        "fn main() {}
",
    )
    .unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let Json(response) = read_directory(
        State(state),
        Ok(Query(FileQuery {
            path: root.to_string_lossy().into_owned(),
            project_id: Some(project.project_id),
            session_id: None,
        })),
    )
    .await
    .unwrap();

    assert_eq!(
        response.path,
        normalize_user_facing_path(&fs::canonicalize(&root).unwrap()).to_string_lossy()
    );
    assert_eq!(response.entries.len(), 1);
    assert_eq!(response.entries[0].name, "src");
}

// Tests that API router sets local CORS headers.
#[tokio::test]
async fn api_router_sets_local_cors_headers() {
    let response = app_router(test_app_state())
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header(axum::http::header::ORIGIN, "http://127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("request should complete");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN),
        Some(&HeaderValue::from_static("http://127.0.0.1:8787")),
    );
}

// Tests that the health route emits the current wire shape and a non-empty
// `serverInstanceId` that clients use for restart detection.
#[tokio::test]
async fn health_route_reports_current_server_instance() {
    let state = test_app_state();
    let expected_server_instance_id = state.server_instance_id.clone();
    let (status, response): (StatusCode, Value) = request_json(
        &app_router(state),
        Request::builder()
            .method("GET")
            .uri("/api/health")
            .body(Body::empty())
            .unwrap(),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        json!({
            "ok": true,
            "serverInstanceId": expected_server_instance_id,
        })
    );
    // Defensive: the instance id must not be empty, otherwise the
    // client's restart-detection treats it as "unknown" and the
    // whole mechanism becomes a no-op.
    let server_instance_id = response
        .get("serverInstanceId")
        .and_then(Value::as_str)
        .expect("serverInstanceId should be a string");
    assert!(
        !server_instance_id.is_empty(),
        "serverInstanceId must be non-empty so the client can use it \
         for restart detection"
    );
}

// Tests that read and write file accept project ID without session.
#[tokio::test]
async fn read_and_write_file_accept_project_id_without_session() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-file-read-write");
    let existing_file = root.join("src").join("main.rs");
    let new_file = root.join("generated").join("output.rs");

    fs::create_dir_all(existing_file.parent().unwrap()).unwrap();
    fs::write(
        &existing_file,
        "fn main() {}
",
    )
    .unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let Json(read_response) = read_file(
        State(state.clone()),
        Ok(Query(FileQuery {
            path: existing_file.to_string_lossy().into_owned(),
            project_id: Some(project.project_id.clone()),
            session_id: None,
        })),
    )
    .await
    .unwrap();
    assert_eq!(
        read_response.content,
        "fn main() {}
"
    );
    assert_eq!(
        read_response.content_hash.as_deref(),
        Some(file_content_hash(read_response.content.as_bytes()).as_str())
    );
    assert_eq!(
        read_response.size_bytes,
        Some(read_response.content.len() as u64)
    );

    let write_response = write_file(
        State(state),
        Json(WriteFileRequest {
            path: new_file.to_string_lossy().into_owned(),
            content: "pub fn generated() {}
"
            .to_owned(),
            base_hash: None,
            overwrite: false,
            project_id: Some(project.project_id),
            session_id: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(write_response.status(), StatusCode::OK);
    let write_response: FileResponse =
        serde_json::from_slice(&to_bytes(write_response.into_body(), 2048).await.unwrap()).unwrap();
    assert_eq!(
        write_response.path,
        normalize_user_facing_path(&new_file).to_string_lossy()
    );
    assert_eq!(
        fs::read_to_string(&new_file).unwrap(),
        "pub fn generated() {}
"
    );
    assert_eq!(
        write_response.content_hash.as_deref(),
        Some(file_content_hash(write_response.content.as_bytes()).as_str())
    );
}

#[tokio::test]
async fn write_file_rejects_missing_path_traversal_outside_project() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-file-traversal");
    let outside_root = test_temp_dir().join(format!(
        "termal-project-file-traversal-outside-{}",
        Uuid::new_v4()
    ));
    let outside_file = outside_root.join("escape.rs");
    let traversal_file = root
        .join("missing")
        .join("..")
        .join("..")
        .join(
            outside_root
                .file_name()
                .expect("outside root should have a name"),
        )
        .join("escape.rs");

    fs::create_dir_all(&root).unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let error = match write_file(
        State(state),
        Json(WriteFileRequest {
            path: traversal_file.to_string_lossy().into_owned(),
            content: "pub fn escape() {}\n".to_owned(),
            base_hash: None,
            overwrite: false,
            project_id: Some(project.project_id),
            session_id: None,
        }),
    )
    .await
    {
        Ok(_) => panic!("traversal write should fail"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(
        error
            .message
            .contains("cannot contain unresolved `.` or `..`")
            || error.message.contains("must stay inside project")
    );
    assert!(!outside_file.exists());
    if outside_root.exists() {
        fs::remove_dir_all(outside_root).unwrap();
    }
}

// Tests that write file rejects stale editor base hashes.
#[tokio::test]
async fn write_file_rejects_stale_base_hash() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-file-stale-base");
    let existing_file = root.join("src").join("main.rs");

    fs::create_dir_all(existing_file.parent().unwrap()).unwrap();
    fs::write(&existing_file, "fn main() {}\n").unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let Json(read_response) = read_file(
        State(state.clone()),
        Ok(Query(FileQuery {
            path: existing_file.to_string_lossy().into_owned(),
            project_id: Some(project.project_id.clone()),
            session_id: None,
        })),
    )
    .await
    .unwrap();
    let base_hash = read_response
        .content_hash
        .expect("read response should include a content hash");

    fs::write(&existing_file, "fn main() { println!(\"agent\"); }\n").unwrap();

    let error = match write_file(
        State(state.clone()),
        Json(WriteFileRequest {
            path: existing_file.to_string_lossy().into_owned(),
            content: "fn main() { println!(\"user\"); }\n".to_owned(),
            base_hash: Some(base_hash),
            overwrite: false,
            project_id: Some(project.project_id.clone()),
            session_id: None,
        }),
    )
    .await
    {
        Ok(_) => panic!("stale file write should fail"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("file changed on disk before save"));
    assert_eq!(
        fs::read_to_string(&existing_file).unwrap(),
        "fn main() { println!(\"agent\"); }\n"
    );

    let overwrite_response = write_file(
        State(state),
        Json(WriteFileRequest {
            path: existing_file.to_string_lossy().into_owned(),
            content: "fn main() { println!(\"user\"); }\n".to_owned(),
            base_hash: Some("sha256:stale".to_owned()),
            overwrite: true,
            project_id: Some(project.project_id),
            session_id: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(overwrite_response.status(), StatusCode::OK);
    let overwrite_response: FileResponse = serde_json::from_slice(
        &to_bytes(overwrite_response.into_body(), 2048)
            .await
            .unwrap(),
    )
    .unwrap();

    assert_eq!(
        overwrite_response.content,
        "fn main() { println!(\"user\"); }\n"
    );
    assert_eq!(
        fs::read_to_string(&existing_file).unwrap(),
        "fn main() { println!(\"user\"); }\n"
    );
}

// Tests that read file returns not found for missing project file.
#[tokio::test]
async fn read_file_returns_not_found_for_missing_project_file() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-file-missing");
    let missing_file = root.join("missing.rs");

    fs::create_dir_all(&root).unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let error = match read_file(
        State(state),
        Ok(Query(FileQuery {
            path: missing_file.to_string_lossy().into_owned(),
            project_id: Some(project.project_id),
            session_id: None,
        })),
    )
    .await
    {
        Ok(_) => panic!("missing file read should fail"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert!(error.message.contains("file not found"));
}

// Tests that read directory returns not found for missing project path.
#[tokio::test]
async fn read_directory_returns_not_found_for_missing_project_path() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-directory-missing");
    let missing_dir = root.join("missing");

    fs::create_dir_all(&root).unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let error = match read_directory(
        State(state),
        Ok(Query(FileQuery {
            path: missing_dir.to_string_lossy().into_owned(),
            project_id: Some(project.project_id),
            session_id: None,
        })),
    )
    .await
    {
        Ok(_) => panic!("missing directory read should fail"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert!(error.message.contains("path not found"));
}

// Tests that read file rejects content over size limit.
#[tokio::test]
async fn read_file_rejects_content_over_size_limit() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-file-read-limit");
    let oversized_file = root.join("big.txt");

    fs::create_dir_all(&root).unwrap();
    fs::write(&oversized_file, "a".repeat(MAX_FILE_CONTENT_BYTES + 1)).unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let error = match read_file(
        State(state),
        Ok(Query(FileQuery {
            path: oversized_file.to_string_lossy().into_owned(),
            project_id: Some(project.project_id),
            session_id: None,
        })),
    )
    .await
    {
        Ok(_) => panic!("oversized read should fail"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(error.message.contains("read limit"));
}

// Tests that write file rejects content over size limit.
#[tokio::test]
async fn write_file_rejects_content_over_size_limit() {
    let state = test_app_state();
    let root = TestTempRoot::create("termal-project-file-write-limit");
    let output_file = root.join("generated").join("output.rs");
    let oversized_content = "b".repeat(MAX_FILE_CONTENT_BYTES + 1);

    fs::create_dir_all(&root).unwrap();

    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Project Files".to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();

    let error = match write_file(
        State(state),
        Json(WriteFileRequest {
            path: output_file.to_string_lossy().into_owned(),
            content: oversized_content,
            base_hash: None,
            overwrite: false,
            project_id: Some(project.project_id),
            session_id: None,
        }),
    )
    .await
    {
        Ok(_) => panic!("oversized write should fail"),
        Err(error) => error,
    };

    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(error.message.contains("write limit"));
    assert!(!output_file.exists());
}
