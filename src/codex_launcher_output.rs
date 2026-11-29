// Bounded, transient RUN-locator ingress for an already recognised foreground
// launcher. Native thread/turn/item routing and the original check supply
// identity; output never starts/ends a check or supplies verification credit.
// All artifact/path validation stays in test_run_artifacts.rs.

use super::*;

/// Per attachment and turn. The shell inherits its commandExecution id from
/// Codex. Only a confirmed provider start makes that id usable at startup.
#[derive(Default)]
pub(crate) struct CodexLaunchCalls {
    active: HashSet<String>,
    changed: Arc<tokio::sync::Notify>,
    pending: Vec<PendingLaunchFrame>,
    pending_bytes: usize,
    overflow: bool,
}

struct PendingLaunchFrame {
    request: String,
    method: &'static str,
    frame: Value,
}

impl CodexLaunchCalls {
    pub(crate) fn defer(&mut self, request: &str, method: &str, frame: &Value) {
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
            _ => return,
        };
        if self.overflow {
            return;
        }
        let bytes = serde_json::to_vec(frame).map_or(usize::MAX, |encoded| encoded.len());
        if self.pending.len() >= 64 || bytes > CODEX_DEFERRED_TERMINAL_BYTES - self.pending_bytes {
            self.pending.clear();
            self.overflow = true;
            return;
        }
        self.pending_bytes += bytes;
        self.pending.push(PendingLaunchFrame {
            request: request.to_owned(),
            method,
            frame: frame.clone(),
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
) {
    let pending = std::mem::take(&mut shared.launch_calls.pending);
    shared.launch_calls.pending_bytes = 0;
    shared.launch_calls.overflow = false;
    if shared.terminal_identity_unresolved || !shared.turn_started || shared.turn_id.is_none() {
        return;
    }
    for candidate in pending {
        if candidate.request == request
            && candidate
                .frame
                .pointer("/params/threadId")
                .and_then(Value::as_str)
                == shared.thread_id.as_deref()
            && shared_codex_event_turn_id(&candidate.frame) == shared.turn_id.as_deref()
        {
            shared.launch_calls.observe(
                state,
                session,
                runtime,
                shared.active_turn_generation,
                candidate.method,
                &candidate.frame,
            );
        }
    }
}

pub(crate) struct CodexLauncherOutput {
    pub(crate) check: EngramTurnCheck,
    capture: CodexLauncherLocator,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CodexLauncherLocator {
    line: String,
    skipping_line: bool,
    pub(crate) locator: Option<PathBuf>,
    pub(crate) invalid: bool,
}

impl CodexLauncherOutput {
    pub(crate) fn invalidate(&mut self) {
        self.capture.invalid = true;
    }

    pub(crate) fn same_start(&self, check: &EngramTurnCheck) -> bool {
        self.check.host_turn_ref == check.host_turn_ref
            && self.check.sequence == check.sequence
            && self.check.key == check.key
            && self.check.started_at == check.started_at
            && self.check.command == check.command
            && self.check.target.root == check.target.root
            && Arc::ptr_eq(&self.check.start_basis, &check.start_basis)
    }
}

impl CodexLauncherLocator {
    pub(crate) fn append(&mut self, delta: &str, initial_only: bool) {
        if self.invalid {
            return;
        }
        if delta.len() > 256 * 1024 {
            self.invalid = true;
            return;
        }
        for character in delta.chars() {
            if character == '\n' {
                if !self.skipping_line {
                    let line = self.line.trim();
                    let path = line.strip_prefix("RUN ").map(PathBuf::from).or_else(|| {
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
                    });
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
    pub(crate) fn capture_codex_launcher_output(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        key: &str,
    ) -> Option<CodexLauncherOutput> {
        let inner = self.inner.lock().expect("state mutex poisoned");
        let record = &inner.sessions[inner.find_session_index(session)?];
        if record.runtime.runtime_token().as_ref() != Some(runtime)
            || generation != Some(record.active_turn_generation)
        {
            return None;
        }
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
            check: check.clone(),
            capture: CodexLauncherLocator::default(),
        })
    }

    pub(crate) fn observe_codex_launcher_output(
        &self,
        session: &str,
        runtime: &RuntimeToken,
        generation: Option<u64>,
        output: &mut CodexLauncherOutput,
        delta: &str,
    ) {
        output.capture.append(delta, false);
        {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.find_session_index(session) else {
                return;
            };
            let record = &mut inner.sessions[index];
            if record.runtime.runtime_token().as_ref() != Some(runtime)
                || generation != Some(record.active_turn_generation)
            {
                return;
            }
            let turn = runtime_observation_check_owner(record).map(str::to_owned);
            let Some(check) = record.engram.active_turn_checks.iter_mut().find(|check| {
                output.same_start(check)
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
        let Some(path) = output.capture.locator.as_ref() else {
            return;
        };
        self.observe_test_command_artifact(
            session,
            &EngramObservationProvenance::Ambient,
            &output.check.key,
            &output.check.command.normalized,
            &format!("RUN {}", test_run_display_path(path)),
            false,
        );
    }
}
