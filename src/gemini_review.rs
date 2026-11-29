//! One-shot, host-owned Antigravity print process for a read-only reviewer.
//! The provider sees committed Git objects over stdin. Its presentation stream
//! and ordinary Gemini ACP sessions have no submission authority.
use super::*;
use std::io::Read;

pub(crate) const GEMINI_REVIEW_MODEL: &str = "gemini-4-neon-high";
const MAX_DIFF_BYTES: usize = 1024 * 1024;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct GeminiReviewOrigin {
    pub(crate) model: String,
    pub(crate) conversation_id: String,
    pub(crate) candidate: String,
    pub(crate) base: String,
}

pub(crate) struct GeminiReviewAttempt {
    child: String,
    delegation: String,
    parent: String,
    attempt: u32,
    root: PathBuf,
}

impl GeminiReviewAttempt {
    pub(crate) fn for_child(inner: &StateInner, child: &str) -> Option<Self> {
        let row = &inner.delegations[inner.indexed_delegation_for_child(child)?];
        (row.agent == Agent::Gemini && row.mode == DelegationMode::Reviewer).then(|| Self {
            child: child.to_owned(),
            delegation: row.id.clone(),
            parent: row.parent_session_id.clone(),
            attempt: row.review_result_submission_attempt,
            root: PathBuf::from(&row.cwd),
        })
    }

    pub(crate) fn matches(
        &self,
        row: &DelegationRecord,
        child: &SessionRecord,
        token: &RuntimeToken,
    ) -> bool {
        self.child == row.child_session_id
            && self.child == child.session.id
            && self.delegation == row.id
            && self.parent == row.parent_session_id
            && self.attempt == row.review_result_submission_attempt
            && row.status == DelegationStatus::Running
            && row.agent == Agent::Gemini
            && row.mode == DelegationMode::Reviewer
            && row.write_policy == DelegationWritePolicy::ReadOnly
            && child.session.agent == Agent::Gemini
            && child.session.model == GEMINI_REVIEW_MODEL
            && child.session.parent_delegation_id.as_deref() == Some(self.delegation.as_str())
            && child.session.status == SessionStatus::Active
            && !child.runtime_stop_in_progress
            && child.runtime.matches_runtime_token(token)
    }

    fn require_current(&self, state: &AppState, token: &RuntimeToken) -> Result<()> {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let current = inner
            .indexed_delegation_for_child(&self.child)
            .zip(inner.find_session_index(&self.child))
            .is_some_and(|(d, c)| self.matches(&inner.delegations[d], &inner.sessions[c], token));
        if !current {
            bail!("Gemini reviewer no longer owns the active delegation attempt");
        }
        Ok(())
    }
}

fn review_revisions(git: &PinnedGitRead) -> Result<(String, String)> {
    let status = git.run(
        &[
            "--no-replace-objects",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        false,
    )?;
    if !status.is_empty() {
        bail!("Gemini review requires a clean candidate at the worktree root");
    }
    let ids = String::from_utf8(git.run(
        &[
            "--no-replace-objects",
            "rev-list",
            "--parents",
            "-n",
            "1",
            "HEAD",
        ],
        false,
    )?)?;
    let words: Vec<_> = ids.split_whitespace().collect();
    match words.as_slice() {
        [candidate, base]
            if words.iter().all(|id| {
                matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
            }) =>
        {
            Ok((candidate.to_string(), base.to_string()))
        }
        _ => bail!("Gemini review requires a candidate with one parent"),
    }
}

fn read_frame(reader: &mut impl BufRead, remaining: &mut usize) -> Result<Option<Value>> {
    let mut bytes = Vec::new();
    let limit = (*remaining).min(2 * MAX_DIFF_BYTES);
    let count = reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if count == 0 {
        return Ok(None);
    }
    if count > limit {
        bail!("Gemini review output exceeded its bounded stream");
    }
    *remaining -= count;
    Ok(Some(
        serde_json::from_slice(&bytes).context("invalid Gemini review protocol frame")?,
    ))
}

fn review_hello(frame: &Value, schema: &Value) -> Result<String> {
    if frame["event"] != "init"
        || frame["init"]["permission_mode"] != "strict"
        || frame["init"]["model"] != GEMINI_REVIEW_MODEL
        || frame["init"]["json_schema"] != *schema
    {
        bail!("installed Gemini CLI did not confirm strict headless structured review capability");
    }
    let id = frame["conversation_id"]
        .as_str()
        .context("Gemini init lacked a conversation id")?;
    Uuid::parse_str(id).context("invalid Gemini review conversation id")?;
    Ok(id.to_owned())
}

fn review_response(
    reader: &mut impl BufRead,
    remaining: &mut usize,
    conversation: &str,
    schema: &Value,
) -> Result<SubmitDelegationReviewResultRequest> {
    let mut submission = None;
    while let Some(frame) = read_frame(reader, remaining)? {
        if submission.is_some() {
            bail!("unexpected frame after terminal Gemini review result");
        }
        match frame["event"].as_str() {
            Some("step_update") if frame["step_update"]["conversation_id"] == conversation => (),
            Some("result") => {
                let body = &frame["result"];
                if body["conversation_id"] != conversation
                    || body["status"] != "SUCCESS"
                    || body["json_schema"] != *schema
                {
                    bail!(
                        "Gemini review did not return a successful result for the original conversation and schema"
                    );
                }
                submission = Some(
                    serde_json::from_value(body["structured_output"].clone())
                        .context("missing or invalid structured Gemini review result")?,
                );
            }
            _ => bail!("unexpected Gemini review stream event"),
        }
    }
    submission.context("Gemini exited without a structured review result")
}

struct ReviewDirectory(PathBuf);
impl Drop for ReviewDirectory {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir(&self.0) {
            eprintln!(
                "Gemini reviewer could not remove its empty directory {}: {err}",
                self.0.display()
            );
        }
    }
}

pub(crate) fn spawn_gemini_review(
    state: AppState,
    attempt: GeminiReviewAttempt,
) -> Result<AcpRuntimeHandle> {
    if !state.agent_runtime_spawning_enabled {
        bail!("agent runtime spawning is disabled");
    }
    let runtime_id = Uuid::new_v4().to_string();
    let directory = state
        .persistence_path
        .parent()
        .context("missing host state directory")?
        .join(format!("gemini-review-{runtime_id}"));
    fs::create_dir(&directory)?;
    let directory = ReviewDirectory(directory);
    let schema = delegation_review_result_schema();
    let mut command = dedicated_provider_command(|| {
        let executable =
            resolve_gemini_executable().context("native Antigravity CLI unavailable")?;
        if executable.starts_with(fs::canonicalize(&attempt.root)?) {
            bail!("Gemini reviewer executable must be outside the reviewed worktree");
        }
        let mut command = Command::new(executable);
        command.args([
            "--print",
            "",
            "--mode",
            "plan",
            "--model",
            GEMINI_REVIEW_MODEL,
            "--settings",
            r#"{"toolPermission":"strict","allowNonWorkspaceAccess":false}"#,
            "--disable-slash-commands",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--json-schema",
            &schema.to_string(),
            "--print-timeout",
            "15m",
        ]);
        Ok(command)
    })?;
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("TERMAL_") || name.starts_with("ENGRAM_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(&directory.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let DedicatedRuntimeChild {
        process,
        mut stdin,
        stdout,
        mut stderr,
        #[cfg(windows)]
        tree,
        #[cfg(windows)]
        mut launch_guard,
    } = spawn_dedicated_runtime(&mut command, "Gemini reviewer")?;
    #[cfg(windows)]
    launch_guard.resume(&process, &tree)?;
    let (input_tx, input_rx) = mpsc::channel();
    let handle = AcpRuntimeHandle {
        agent: AcpAgent::Gemini,
        runtime_id: runtime_id.clone(),
        input_tx,
        process: process.clone(),
        #[cfg(windows)]
        process_tree: Some(tree),
        turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
    };
    let worker = handle.clone();
    let watchdog = handle.clone();
    let (done, completed) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if matches!(
            completed.recv_timeout(Duration::from_secs(16 * 60)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            let _ = watchdog.kill();
        }
    });
    std::thread::spawn(move || {
        let _ = io::copy(&mut stderr, &mut io::sink());
    });
    std::thread::spawn(move || {
        let token = RuntimeToken::Acp(runtime_id);
        let outcome = (|| -> Result<()> {
            let AcpRuntimeCommand::Prompt(prompt) =
                input_rx.recv_timeout(Duration::from_secs(60))?
            else {
                bail!("Gemini review stopped before dispatch");
            };
            let mut reader = BufReader::new(stdout);
            let mut remaining = MAX_STREAM_BYTES;
            let first = read_frame(&mut reader, &mut remaining)?
                .context("installed Gemini CLI lacks strict headless review capability")?;
            let conversation_id = review_hello(&first, &schema)?;
            let git = PinnedGitRead::new(&attempt.root)?;
            let (candidate, base) = review_revisions(&git)?;
            let diff = git.run(
                &[
                    "--no-replace-objects",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--no-color",
                    "--binary",
                    &base,
                    &candidate,
                    "--",
                ],
                false,
            )?;
            if diff.len() > MAX_DIFF_BYTES {
                bail!("candidate diff exceeds the Gemini review input limit");
            }
            let diff = String::from_utf8(diff).context("Gemini review requires a UTF-8 diff")?;
            if diff.lines().any(|line| line == "GIT binary patch") {
                bail!("Gemini review cannot inspect binary changes");
            }
            attempt.require_current(&state, &token)?;
            let content = format!(
                "{}\n\nCandidate: {candidate}\nBase: {base}\n\n{diff}",
                prompt.prompt
            );
            serde_json::to_writer(
                &mut stdin,
                &json!({"event":"user","message":{"content":content}}),
            )?;
            stdin.write_all(b"\n")?;
            stdin.flush()?;
            drop(stdin);
            let result = review_response(&mut reader, &mut remaining, &conversation_id, &schema)?;
            if !process.wait()?.success() {
                bail!("Gemini reviewer exited unsuccessfully");
            }
            if review_revisions(&PinnedGitRead::new(&attempt.root)?)?
                != (candidate.clone(), base.clone())
            {
                bail!("Gemini review source changed during the provider turn");
            }
            let origin = GeminiReviewOrigin {
                model: GEMINI_REVIEW_MODEL.into(),
                conversation_id,
                candidate,
                base,
            };
            let validated = state
                .validate_review_submission_from(
                    &attempt.child,
                    result,
                    Some((&attempt, &token, origin)),
                )
                .map_err(|e| anyhow!(e.message))?;
            state
                .persist_validated_delegation_review_submission(&validated)
                .map_err(|e| anyhow!(e.message))?;
            Ok(())
        })();
        if outcome.is_err() {
            let _ = worker.kill();
            let _ = process.wait();
        }
        drop(done);
        set_acp_turn_active(&worker.turn_lifecycle, false);
        if outcome.is_ok() {
            let _ = state.finish_turn_ok_if_runtime_matches(&attempt.child, &token);
        }
        let message = outcome.err().map(|err| format!("{err:#}"));
        let _ =
            state.handle_runtime_root_exit_if_matches(&attempt.child, &token, message.as_deref());
        drop(directory);
    });
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_review_requires_original_strict_init_and_one_terminal_structured_result() {
        let schema = delegation_review_result_schema();
        let conversation = Uuid::new_v4().to_string();
        let hello = json!({"event":"init","conversation_id":conversation,
            "init":{"permission_mode":"strict","model":GEMINI_REVIEW_MODEL,"json_schema":schema}});
        assert_eq!(review_hello(&hello, &schema).unwrap(), conversation);
        for (key, value) in [
            ("permission_mode", json!("request-review")),
            ("model", json!("default")),
            ("json_schema", json!({})),
        ] {
            let mut altered = hello.clone();
            altered["init"][key] = value;
            assert!(review_hello(&altered, &schema).is_err());
        }
        let payload = json!({"schemaVersion":1,"status":"completed","summary":"reviewed committed input",
            "findings":[],"commandsRun":[],"filesInspected":[],"notes":[],"suggestedTrackerUpdates":[]});
        let result = json!({"event":"result","result":{"status":"SUCCESS","conversation_id":conversation,
            "json_schema":schema,"response":"presentation only","structured_output":payload}});
        let parse = |frames: Vec<Value>| {
            let data = frames
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            let mut budget = MAX_STREAM_BYTES;
            review_response(&mut data.as_bytes(), &mut budget, &conversation, &schema)
        };
        assert_eq!(
            parse(vec![result.clone()]).unwrap().summary,
            "reviewed committed input"
        );
        let prose = json!({"event":"step_update","step_update":{"conversation_id":conversation,
            "text_delta":result.to_string()}});
        assert!(parse(vec![prose]).is_err());
        assert!(parse(vec![result.clone(), result.clone()]).is_err());
        for (key, value) in [
            ("status", json!("ERROR")),
            ("conversation_id", json!("other")),
            ("structured_output", Value::Null),
            ("json_schema", json!({})),
        ] {
            let mut altered = result.clone();
            altered["result"][key] = value;
            assert!(parse(vec![altered]).is_err());
        }
    }
}
