// Registered launcher notices use real recorder replies and independent run
// artifacts. Ordinary observations never confer native verification credit.
use super::*;

const COMMAND: &str =
    "node scripts/test-launcher.mjs focused -- node --test scripts/test-launcher.test.mjs";
const DETACHED_COMMAND: &str = "node scripts/test-launcher.mjs focused --detach --notify coordinator -- node --test scripts/test-launcher.test.mjs";
const KEY: &str = "live-launcher";
const COMMITTED_COMMAND: &str = "node scripts/test-launcher.mjs focused --input commit -- node --test scripts/test-launcher.test.mjs";

fn receipt_source_fixture(root: &FsPath) -> Value {
    // Bind the supplied owner record to the fixture's committed run.
    let mut source = launcher_source_id_fixture();
    source["commit"] = json!(run_git_test_command_output(root, &["rev-parse", "HEAD"]).trim());
    source
}

struct RegisteredLauncherTurn {
    turn: EOCheckedTurn,
    recorder: SessionRecorder,
    run_id: String,
    directory: PathBuf,
    started: String,
    command: String,
    source_id: Option<Value>,
}

struct CommittedWorktreeOverlaySeed {
    config_bytes: Vec<u8>,
    wt_head_bytes: Vec<u8>,
    wt_commondir_bytes: Vec<u8>,
    wt_index_bytes: Vec<u8>,
    wt_dirs: Vec<PathBuf>,
    wt_files: Vec<(PathBuf, Vec<u8>)>,
}

impl CommittedWorktreeOverlaySeed {
    fn assert_ordinary_dir(path: &FsPath) {
        let metadata = fs::symlink_metadata(path).unwrap();
        assert!(
            !crate::host_reads::bounded_file_read::file_metadata_is_link(&metadata)
                && metadata.is_dir(),
            "expected ordinary directory: {}",
            path.display()
        );
    }

    fn assert_ordinary_file(path: &FsPath) {
        let metadata = fs::symlink_metadata(path).unwrap();
        assert!(
            !crate::host_reads::bounded_file_read::file_metadata_is_link(&metadata)
                && metadata.is_file(),
            "expected ordinary regular file: {}",
            path.display()
        );
    }

    fn assert_no_top_level_locks(dir: &FsPath) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry_path = entry.unwrap().path();
            assert!(
                !entry_path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lock")),
                "Git seed contains a top-level lock file: {}",
                entry_path.display()
            );
        }
    }

    fn ensure_ordinary_dir_all(root: &FsPath, relative: &FsPath) {
        let mut current = root.to_path_buf();
        for component in relative.components() {
            let std::path::Component::Normal(part) = component else {
                panic!("seed path must be relative: {}", relative.display());
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current).unwrap();
                }
                Ok(metadata) => {
                    assert!(
                        !crate::host_reads::bounded_file_read::file_metadata_is_link(&metadata)
                            && metadata.is_dir(),
                        "destination contains non-directory or link: {}",
                        current.display()
                    );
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
            .unwrap_or_else(|err| panic!("failed to create {}: {err}", path.display()));
        file.write_all(bytes).unwrap();
    }

    fn git_pointer_path(path: &FsPath) -> String {
        let normalized = normalize_user_facing_path(path)
            .to_string_lossy()
            .into_owned();
        #[cfg(windows)]
        {
            normalized.replace('\\', "/")
        }
        #[cfg(not(windows))]
        {
            normalized
        }
    }

    fn snapshot_worktree_entries(
        root: &FsPath,
        relative: &FsPath,
        dirs: &mut Vec<PathBuf>,
        files: &mut Vec<(PathBuf, Vec<u8>)>,
    ) {
        let dir_path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        for entry in fs::read_dir(&dir_path).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if relative.as_os_str().is_empty() && name == ".git" {
                continue;
            }
            let child_rel = relative.join(&name);
            let child_path = root.join(&child_rel);
            let metadata = fs::symlink_metadata(&child_path).unwrap();
            assert!(
                !crate::host_reads::bounded_file_read::file_metadata_is_link(&metadata),
                "Git worktree seed contains a link: {}",
                child_path.display()
            );
            if metadata.is_dir() {
                dirs.push(child_rel.clone());
                Self::snapshot_worktree_entries(root, &child_rel, dirs, files);
            } else {
                assert!(
                    metadata.is_file(),
                    "Git worktree seed contains a special file: {}",
                    child_path.display()
                );
                assert!(
                    !child_path
                        .extension()
                        .and_then(|value| value.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lock")),
                    "Git worktree seed contains a lock file: {}",
                    child_path.display()
                );
                files.push((child_rel, fs::read(&child_path).unwrap()));
            }
        }
    }

    fn capture() -> Self {
        let _placement = TestTempRootDirectoryScope::repository_local();
        let seed = TestTempRoot::create("registered-launcher-wt-seed");
        prepare_eo_repository(seed.path());
        run_git_test_command(seed.path(), &["config", "core.autocrlf", "false"]);
        let worktree = seed.path().join(".worktrees").join("wt");
        run_git_test_command(
            seed.path(),
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "wt",
                worktree.to_str().unwrap(),
            ],
        );
        Self::assert_ordinary_dir(seed.path());
        let git_dir = seed.path().join(".git");
        Self::assert_ordinary_dir(&git_dir);
        Self::assert_no_top_level_locks(&git_dir);
        let wt_meta_dir = git_dir.join("worktrees").join("wt");
        Self::assert_ordinary_dir(&git_dir.join("worktrees"));
        Self::assert_ordinary_dir(&wt_meta_dir);
        Self::assert_no_top_level_locks(&wt_meta_dir);
        Self::assert_ordinary_dir(&seed.path().join(".worktrees"));
        Self::assert_ordinary_dir(&worktree);

        let config_path = git_dir.join("config");
        Self::assert_ordinary_file(&config_path);
        let objects_dir = git_dir.join("objects");
        Self::assert_ordinary_dir(&objects_dir);
        let objects_info_dir = objects_dir.join("info");
        match fs::symlink_metadata(&objects_info_dir) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(metadata) => {
                assert!(
                    !crate::host_reads::bounded_file_read::file_metadata_is_link(&metadata)
                        && metadata.is_dir(),
                    "Git worktree seed objects/info must be an ordinary directory: {}",
                    objects_info_dir.display()
                );
                let alternates = objects_info_dir.join("alternates");
                assert!(
                    matches!(
                        fs::symlink_metadata(&alternates),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound
                    ),
                    "Git worktree seed must not depend on alternates"
                );
            }
            Err(err) => panic!("failed to inspect {}: {err}", objects_info_dir.display()),
        }
        let config = git_command()
            .current_dir(seed.path())
            .args(["config", "--no-includes", "--file"])
            .arg(&config_path)
            .args(["--get-regexp", "core[.]worktree|include"])
            .output()
            .unwrap();
        assert_eq!(
            config.status.code(),
            Some(1),
            "Git worktree seed config must have no worktree override or include: {:?}",
            config
        );

        let wt_head_path = wt_meta_dir.join("HEAD");
        let wt_commondir_path = wt_meta_dir.join("commondir");
        let wt_index_path = wt_meta_dir.join("index");
        Self::assert_ordinary_file(&wt_head_path);
        Self::assert_ordinary_file(&wt_commondir_path);
        Self::assert_ordinary_file(&wt_index_path);
        Self::assert_ordinary_file(&worktree.join(".git"));

        let mut wt_dirs = Vec::new();
        let mut wt_files = Vec::new();
        Self::snapshot_worktree_entries(&worktree, FsPath::new(""), &mut wt_dirs, &mut wt_files);
        Self {
            config_bytes: fs::read(&config_path).unwrap(),
            wt_head_bytes: fs::read(&wt_head_path).unwrap(),
            wt_commondir_bytes: fs::read(&wt_commondir_path).unwrap(),
            wt_index_bytes: fs::read(&wt_index_path).unwrap(),
            wt_dirs,
            wt_files,
        }
    }

    fn materialize(&self, main_root: &FsPath, worktree: &FsPath) {
        Self::assert_ordinary_dir(main_root);
        let git_dir = main_root.join(".git");
        Self::assert_ordinary_dir(&git_dir);

        let config_path = git_dir.join("config");
        Self::assert_ordinary_file(&config_path);
        fs::write(&config_path, &self.config_bytes).unwrap();

        let head_path = git_dir.join("HEAD");
        Self::assert_ordinary_file(&head_path);
        let head_contents = fs::read_to_string(&head_path).unwrap();
        let head_ref_rel = head_contents
            .trim()
            .strip_prefix("ref: ")
            .unwrap_or_else(|| panic!("expected symbolic HEAD ref, got: {head_contents:?}"));
        let branch_rel = head_ref_rel
            .strip_prefix("refs/heads/")
            .unwrap_or_else(|| panic!("expected HEAD under refs/heads/, got: {head_ref_rel:?}"));
        let branch_components: Vec<_> = FsPath::new(branch_rel).components().collect();
        assert!(
            !branch_components.is_empty(),
            "HEAD branch path must have components: {head_ref_rel:?}"
        );
        Self::assert_ordinary_dir(&git_dir.join("refs"));
        let heads_dir = git_dir.join("refs/heads");
        Self::assert_ordinary_dir(&heads_dir);
        let mut head_ref_path = heads_dir.clone();
        for (idx, component) in branch_components.iter().enumerate() {
            let std::path::Component::Normal(part) = component else {
                panic!(
                    "HEAD ref must be a clean relative path under refs/heads/: {head_ref_rel:?}"
                );
            };
            assert!(
                part.to_str()
                    .is_some_and(|text| !text.contains(':') && !text.contains('\\')),
                "HEAD ref component must not contain drive prefixes or separators: {head_ref_rel:?}"
            );
            head_ref_path.push(part);
            assert!(
                head_ref_path.starts_with(&heads_dir),
                "HEAD ref escaped refs/heads/: {head_ref_rel:?}"
            );
            if idx + 1 < branch_components.len() {
                Self::assert_ordinary_dir(&head_ref_path);
            }
        }
        Self::assert_ordinary_file(&head_ref_path);
        let head_sha = fs::read(&head_ref_path).unwrap();
        Self::write_new_regular_file(&heads_dir.join("wt"), &head_sha);

        Self::ensure_ordinary_dir_all(&git_dir, FsPath::new("worktrees/wt"));
        let wt_meta_dir = git_dir.join("worktrees/wt");
        Self::write_new_regular_file(&wt_meta_dir.join("HEAD"), &self.wt_head_bytes);
        Self::write_new_regular_file(&wt_meta_dir.join("commondir"), &self.wt_commondir_bytes);
        Self::write_new_regular_file(&wt_meta_dir.join("index"), &self.wt_index_bytes);
        let wt_git_pointer = format!("{}\n", Self::git_pointer_path(&worktree.join(".git")));
        Self::write_new_regular_file(&wt_meta_dir.join("gitdir"), wt_git_pointer.as_bytes());

        let wt_relative = worktree
            .strip_prefix(main_root)
            .expect("linked worktree must be inside main_root");
        Self::ensure_ordinary_dir_all(main_root, wt_relative);
        assert!(
            fs::read_dir(worktree).unwrap().next().is_none(),
            "destination linked worktree must be empty: {}",
            worktree.display()
        );
        let main_wt_pointer = format!("gitdir: {}\n", Self::git_pointer_path(&wt_meta_dir));
        Self::write_new_regular_file(&worktree.join(".git"), main_wt_pointer.as_bytes());
        for dir in &self.wt_dirs {
            Self::ensure_ordinary_dir_all(worktree, dir);
        }
        for (relative, bytes) in &self.wt_files {
            if let Some(parent) = relative.parent() {
                if !parent.as_os_str().is_empty() {
                    Self::ensure_ordinary_dir_all(worktree, parent);
                }
            }
            Self::write_new_regular_file(&worktree.join(relative), bytes);
        }
    }
}

fn materialize_committed_linked_worktree(main_root: &FsPath, worktree: &FsPath) {
    static SEED: std::sync::OnceLock<CommittedWorktreeOverlaySeed> = std::sync::OnceLock::new();
    SEED.get_or_init(CommittedWorktreeOverlaySeed::capture)
        .materialize(main_root, worktree);
}

#[test]
fn committed_turn_linked_worktree_seed_matches_live_git_worktree() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = RegisteredLauncherTurn::committed_turn("seed-worktree-integrity");
    let worktree = turn.root.join(".worktrees").join("wt");
    assert_eq!(
        normalize_user_facing_path(&fs::canonicalize(&worktree).unwrap()),
        normalize_user_facing_path(
            &fs::canonicalize(run_git_test_command_output(
                &worktree,
                &["rev-parse", "--show-toplevel"]
            ))
            .unwrap()
        )
    );
    assert_eq!(
        normalize_user_facing_path(&fs::canonicalize(turn.root.join(".git")).unwrap()),
        normalize_user_facing_path(
            &fs::canonicalize(run_git_test_command_output(
                &worktree,
                &["rev-parse", "--git-common-dir"]
            ))
            .unwrap()
        )
    );
    assert_eq!(
        run_git_test_command_output(&worktree, &["rev-parse", "HEAD"]),
        run_git_test_command_output(&turn.root, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        run_git_test_command_output(&worktree, &["symbolic-ref", "--short", "HEAD"]),
        "wt"
    );
    assert_eq!(
        run_git_test_command_output(&worktree, &["config", "--get", "core.autocrlf"]),
        "false"
    );
    assert!(
        run_git_test_command_output(&worktree, &["status", "--porcelain"]).is_empty(),
        "seeded linked worktree must start clean"
    );
    let list = run_git_test_command_output(&turn.root, &["worktree", "list", "--porcelain"]);
    assert!(
        list.contains("branch refs/heads/wt"),
        "main repository must register the seeded linked worktree: {list}"
    );
    assert!(
        !list
            .lines()
            .any(|line| line == "prunable" || line.starts_with("prunable ")),
        "seeded linked worktree must not be prunable: {list}"
    );
    let prune = git_command()
        .current_dir(&turn.root)
        .args(["worktree", "prune", "--dry-run", "--verbose"])
        .output()
        .unwrap();
    assert!(
        prune.status.success() && prune.stdout.is_empty() && prune.stderr.is_empty(),
        "seeded linked worktree must not be reported by worktree prune: {:?}",
        prune
    );
}

impl RegisteredLauncherTurn {
    fn start() -> Self {
        Self::with_turn(EOCheckedTurn::start("registered-launcher-close", true))
    }

    fn with_turn(turn: EOCheckedTurn) -> Self {
        let mut recorder = turn.recorder();
        let cwd = turn.record(|record| {
            record
                .engram
                .observed_source_root()
                .map(|root| root.root.clone())
        });
        recorder
            .command_started_in(KEY, COMMAND, Some(COMMAND), cwd.as_deref())
            .unwrap();
        Self::after_start(turn, recorder)
    }

    fn after_start(turn: EOCheckedTurn, recorder: SessionRecorder) -> Self {
        Self::after_start_with_input(turn, recorder, false)
    }

    fn committed() -> Self {
        let turn = Self::committed_turn("received-launcher-notice");
        let cwd = turn.record(|record| record.engram.observed_source_root().unwrap().root.clone());
        let mut recorder = turn.recorder();
        recorder
            .command_started_in(KEY, COMMITTED_COMMAND, Some(COMMITTED_COMMAND), Some(&cwd))
            .unwrap();
        Self::after_start_with_input(turn, recorder, true)
    }

    /// A committed run whose only stage is a lint check: its record names
    /// no test producer, so no launch observation row is associated with it.
    fn committed_lint() -> Self {
        let turn = Self::committed_turn("received-lint-notice");
        let cwd = turn.record(|record| record.engram.observed_source_root().unwrap().root.clone());
        let mut recorder = turn.recorder();
        recorder
            .command_started_in(KEY, COMMITTED_COMMAND, Some(COMMITTED_COMMAND), Some(&cwd))
            .unwrap();
        Self::after_start_with_stage(
            turn,
            recorder,
            true,
            &["node", "scripts/check-doc-links.mjs"],
            COMMITTED_COMMAND,
        )
    }

    fn committed_turn(label: &str) -> EOCheckedTurn {
        let turn = EOCheckedTurn::idle(label, true);
        // The production reader ignores global/system Git configuration.
        // Pin fixture checkout conversion locally via the seeded worktree
        // overlay so a Windows system autocrlf setting cannot dirty its bytes
        // when the pinned verifier reads them. Never change global config.
        let worktree = turn.root.join(".worktrees").join("wt");
        materialize_committed_linked_worktree(&turn.root, &worktree);
        let binding = turn.record(|record| record.engram.work_binding.clone().unwrap());
        turn.state
            .name_engram_source_root(
                &turn.session_id,
                EngramSourceRootRequest {
                    work: binding.work_id,
                    path: Some(Some(worktree.to_string_lossy().into_owned())),
                },
            )
            .unwrap();
        turn.begin("Run the committed checks.");
        turn
    }

    fn after_start_with_input(
        turn: EOCheckedTurn,
        recorder: SessionRecorder,
        committed: bool,
    ) -> Self {
        Self::after_start_with_stage(
            turn,
            recorder,
            committed,
            &["node", "--test", "scripts/test-launcher.test.mjs"],
            if committed {
                COMMITTED_COMMAND
            } else {
                COMMAND
            },
        )
    }

    fn after_start_with_stage(
        turn: EOCheckedTurn,
        recorder: SessionRecorder,
        committed: bool,
        argv: &[&str],
        command: &str,
    ) -> Self {
        let launch_only = command == DETACHED_COMMAND;
        turn.wait_for_snapshots();
        let open = turn.record(|record| {
            record
                .engram
                .active_turn_checks
                .iter()
                .filter(|check| check.end.is_none())
                .count()
        });
        assert_eq!(open, usize::from(!launch_only));
        let started = engram_command_started_at();
        let run_id = format!("test-{}", Uuid::new_v4());
        let root = turn.record(|record| {
            if launch_only {
                return PathBuf::from(&record.engram.observed_source_root().unwrap().root);
            }
            record
                .engram
                .active_turn_checks
                .iter()
                .find(|check| check.key == KEY)
                .unwrap()
                .target
                .root
                .clone()
        });
        let directory = EngramHost::run_artifact_directory(&root)
            .unwrap()
            .join(&run_id);
        fs::create_dir_all(&directory).unwrap();
        let mut request = json!({
            "runId": run_id, "root": root.to_string_lossy(),
            "owner": turn.session_id, "creatorPid": std::process::id(),
            "started": started, "full": false, "detached": command == DETACHED_COMMAND,
            "stages": [{ "name": "focused", "command": argv[0], "args": &argv[1..] }],
        });
        let source_id = committed.then(|| receipt_source_fixture(&root));
        if let Some(source) = &source_id {
            request["input"] = json!("commit");
            request["sourceId"] = source.clone();
        }
        fs::write(
            directory.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        let fixture = Self {
            turn,
            recorder,
            run_id,
            directory,
            started,
            command: command.to_owned(),
            source_id,
        };
        fixture.write_results("running");
        assert_eq!(
            TestRunDisk::read(&fixture.directory, None)
                .unwrap()
                .state(&|_, _| false),
            TestRunState::Running
        );
        let ack = fixture
            .turn
            .state
            .register_test_run(
                &fixture.turn.session_id,
                RegisterTestRunRequest {
                    run_id: fixture.run_id.clone(),
                    run_directory: test_run_display_path(&fixture.directory),
                },
            )
            .expect("durable registration precedes terminal publication");
        assert!(ack.registered);
        fixture.assert_unindexed();
        fixture
    }

    fn write_results(&self, state: &str) {
        let results = if state == "running" {
            json!({ "runId": self.run_id, "state": state, "started": self.started,
                "pid": std::process::id(), "heartbeat": { "at": test_run_timestamp(), "everyMs": 60_000 },
                "stages": [{ "name": "focused", "state": state }] })
        } else {
            json!({ "runId": self.run_id, "state": state, "started": self.started,
                "ended": test_run_timestamp(), "exitCode": if state == "passed" { 0 } else { 1 },
                "stages": [{ "name": "focused", "state": state, "code": if state == "passed" { 0 } else { 1 } }] })
        };
        fs::write(
            self.directory.join("results.json"),
            serde_json::to_vec(&results).unwrap(),
        )
        .unwrap();
    }

    fn background_reply(&mut self) {
        // The provider's real reply carries a locator and explicitly says the
        // process has not ended. No direct artifact-owner injection.
        self.recorder
            .command_completed_with_exit(
                KEY,
                &self.command,
                &format!("RUN {}", test_run_display_path(&self.directory)),
                CommandStatus::Running,
                EngramCommandExit::NotFinished,
            )
            .unwrap();
        let (associated, open) = {
            let mut inner = self.turn.state.inner.lock().unwrap();
            let associated = inner.test_run_observations.values().any(|row| {
                row.artifact
                    .as_ref()
                    .is_some_and(|artifact| artifact.run_id == self.run_id)
            });
            let record = &inner.sessions[inner.find_session_index(&self.turn.session_id).unwrap()];
            let open = record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == KEY && check.end.is_none());
            // Only the process-local projection is absent at the publication
            // boundary; durable registration and original observation remain.
            inner.test_runs.entries.clear();
            (associated, open)
        };
        assert!(associated);
        assert!(open, "a NotFinished launcher reply cannot end its check");
        self.assert_unindexed();
    }

    // Synthetic launcher/producer facts through the production body builder
    // and receipt owner; no executed consumer credit is asserted by the fixture.
    fn receive(&self, passed: bool) -> EngramVerificationRecordReceipt {
        self.receive_until(passed, None).0
    }

    fn receive_until(
        &self,
        passed: bool,
        deadline: Option<std::time::Instant>,
    ) -> (
        EngramVerificationRecordReceipt,
        EngramVerificationRecordSettlement,
    ) {
        self.receive_until_with(passed, deadline, &|| {})
    }

    /// `receive_until`, calling `before_completion` once the record is
    /// prepared and answered, before the host completes it.
    fn receive_until_with(
        &self,
        passed: bool,
        deadline: Option<std::time::Instant>,
        before_completion: &dyn Fn(),
    ) -> (
        EngramVerificationRecordReceipt,
        EngramVerificationRecordSettlement,
    ) {
        let registration =
            self.turn.state.inner.lock().unwrap().test_run_registrations[&self.run_id].clone();
        let source_before = self
            .source_id
            .as_ref()
            .expect("a native receipt has an admitted owner identity");
        let head = source_before["commit"].as_str().unwrap();
        let source_after = source_before.clone();
        let at = test_run_timestamp();
        fs::write(self.directory.join("results.json"), serde_json::to_vec(&json!({
            "runId":self.run_id, "state":if passed {"passed"} else {"failed"},
            "started":self.started, "ended":at, "exitCode":if passed {0} else {1},
            "sourceIdBefore":source_before, "sourceIdAfter":source_after,
            "stages":[{"name":"focused", "state":if passed {"passed"} else {"failed"},
                "code":if passed {0} else {1}, "started":at, "ended":at}],
            // As the launcher writes it: a failed run is never eligible.
            "input":{"kind":"commit", "commit":head, "cleanBefore":true,
                "after":{"commit":head,"clean":true,"paths":[]}, "outcome":"clean","eligible":passed}
        })).unwrap()).unwrap();
        let EngramVerificationRecordPrepared::Ready(frozen) =
            engram_verification_record_prepare(&registration)
        else {
            panic!("clean committed fixture is ready");
        };
        let receipt = EngramVerificationRecordReceipt {
            operation: "0123456789abcdef0123456789abcdef".into(),
            producer: "0123456789abcdef0123456789abcdef".into(),
            verifications: vec![EngramVerificationRecordVerification {
                stage: "focused".into(),
                record_id: "fedcba9876543210fedcba9876543210".into(),
            }],
            run_outcome: frozen.body.run.outcome,
        };
        before_completion();
        let settlement = self.turn.state.complete_engram_verification_record_until(
            &registration,
            &frozen.body,
            &receipt,
            deadline.unwrap_or_else(|| std::time::Instant::now() + DEADLOCK_GUARD),
        );
        self.wait_for_received_notices();
        let inner = self.turn.state.inner.lock().unwrap();
        let ack = inner.test_run_registrations[&self.run_id]
            .verification_record
            .as_ref();
        if let EngramVerificationRecordSettlement::Unassociated { reason } = &settlement {
            assert!(matches!(ack, Some(TestRunVerificationAck::Unassociated {
                reason: stored, receipt: original, ..
            }) if stored == reason && original == &receipt));
        } else {
            assert!(matches!(
                ack,
                Some(
                    TestRunVerificationAck::Received { .. }
                        | TestRunVerificationAck::Settled { .. }
                )
            ));
        }
        (receipt, settlement)
    }

    fn receive_not_durable(&mut self) -> EngramVerificationRecordReceipt {
        let original_writer = self.turn.state.persist_tx.clone();
        let (held_tx, held_writer) = mpsc::channel();
        self.turn.state.persist_tx = held_tx;
        let expired = self.turn.state.engram_budget_clock().now() - Duration::from_secs(1);
        let (receipt, settlement) = self.receive_until(true, Some(expired));
        assert!(matches!(
            settlement,
            EngramVerificationRecordSettlement::NotDurable { .. }
        ));
        self.turn.state.persist_tx = original_writer;
        drop(held_writer);
        let registration =
            self.turn.state.inner.lock().unwrap().test_run_registrations[&self.run_id].clone();
        assert!(matches!(
            registration.verification_record,
            Some(TestRunVerificationAck::Received { .. })
        ));
        assert!(
            ReceivedCheckNotice::read(
                &registration,
                std::time::Instant::now() + phase_sync::BEYOND_DEADLOCK_GUARD
            )
            .is_none(),
            "a held receipt cannot start presentation or renew its failed association fence"
        );
        receipt
    }

    fn assert_unindexed(&self) {
        let indexed = self
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .find(&self.run_id)
            .is_some();
        assert!(!indexed);
    }

    fn line(&self) -> (String, bool) {
        self.turn.record(|record| {
            (
                record
                    .engram
                    .pending_source_root_line
                    .clone()
                    .unwrap_or_default(),
                record
                    .engram
                    .unended_check_closures
                    .iter()
                    .any(|closed| closed.key == KEY),
            )
        })
    }

    fn finish(&self) -> (String, bool) {
        let observation = self.turn.finish();
        self.wait_for_received_notices();
        assert_ordinary_observation_has_no_native_credit(&self.turn, &observation);
        let checks = observation["occurrence"]["observed_checks"]
            .as_array()
            .unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0]["observed_result"], "indeterminate");
        assert!(checks[0].get("finished_at").is_none());
        self.line()
    }

    fn wait_for_received_notices(&self) {
        let captures = &self.turn.state.capture_lifetime;
        let mut workers = captures.state.lock().unwrap();
        while workers.workers.iter().any(|worker| {
            worker.thread.thread().name() == Some("termal-received-launcher-notice")
                && !worker.done.load(std::sync::atomic::Ordering::Acquire)
        }) {
            workers = captures.changed.wait(workers).unwrap();
        }
    }

    fn assert_advice(&self, line: &str) {
        assert!(line.contains(&self.run_id), "{line}");
        assert!(
            !line.to_ascii_lowercase().contains("run it again"),
            "{line}"
        );
        assert!(
            !line.to_ascii_lowercase().contains("run the check again"),
            "{line}"
        );
    }
}

#[test]
fn a_registered_launcher_locator_in_a_codex_output_delta_keeps_its_exact_notice() {
    let (associated, closed, line) = codex_delta_locator_notice("matching", true);
    assert!(
        associated
            && !closed
            && line.contains("correlated with")
            && line.contains("registered launcher run")
            && !line.contains("closed with outcome Unknown"),
        "an exact item's delta locator must survive turn close: associated={associated}, closed={closed}, {line}"
    );
}

fn assert_codex_delta_locator_boundary_rejection(case: &str) {
    let (associated, closed, line) = codex_delta_locator_notice(case, case == "conflicting");
    assert!(
        closed && !line.contains("correlated with") && line.contains("closed with outcome Unknown"),
        "{case}: associated={associated}, closed={closed}, {line}"
    );
    assert_eq!(
        associated,
        case == "conflicting",
        "{case}: only an earlier valid locator remains historical"
    );
}

macro_rules! codex_delta_locator_boundary_rejection_cases {
    ($($name:ident => $case:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                assert_codex_delta_locator_boundary_rejection($case);
            }
        )*
    };
}

codex_delta_locator_boundary_rejection_cases! {
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_wrong_thread => "wrong-thread",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_wrong_turn => "wrong-turn",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_wrong_item => "wrong-item",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_missing_item => "missing-item",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_partial => "partial",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_oversized => "oversized",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_cleared => "cleared",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_conflicting => "conflicting",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_generation => "generation",
    a_codex_delta_locator_keeps_native_identity_and_output_boundaries_runtime => "runtime",
}

#[test]
fn a_codex_delta_locator_keeps_native_identity_and_output_boundaries_split() {
    let (associated, closed, line) = codex_delta_locator_notice("split", true);
    assert!(
        associated && !closed && line.contains("correlated with"),
        "{line}"
    );
}

macro_rules! detached_focused_codex_delta_cases {
    ($($name:ident => ($case:literal, $expected:literal)),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                assert_eq!(
                    codex_delta_locator_notice($case, $expected).0,
                    $expected,
                    "{}",
                    $case
                );
            }
        )*
    };
}

detached_focused_codex_delta_cases! {
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_split => ("detached-split", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_conflict => ("detached-conflict", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_conflict_final_valid => ("detached-conflict-final-valid", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_foreign => ("detached-foreign", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_declined => ("detached-declined", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_command_changed => ("detached-command-changed", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_start_turnless => ("detached-start-turnless", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_both_turnless => ("detached-both-turnless", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_untagged_delta => ("detached-untagged-delta", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_aggregate => ("detached-idless-aggregate", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_late => ("detached-idless-response-late", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_buffered => ("detached-idless-response-buffered", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_turnless_end => ("detached-idless-response-turnless-end", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_closed => ("detached-idless-response-closed", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged => ("detached-idless-response-tagged", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_closed => ("detached-idless-response-tagged-closed", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_many_deltas => ("detached-idless-response-tagged-many-deltas", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_large_end => ("detached-idless-response-tagged-large-end", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_conflicting_tail => ("detached-idless-response-tagged-conflicting-tail", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_delayed_proof => ("detached-idless-response-tagged-delayed-proof", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_foreign_loss => ("detached-idless-response-foreign-loss", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_reused_loss => ("detached-idless-response-reused-loss", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_reused_cut_mirror => ("detached-idless-response-reused-cut-mirror", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_route_distinct_command => ("detached-idless-response-route-distinct-command", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_prestart_loss => ("detached-idless-response-tagged-prestart-loss", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_tagged_cut => ("detached-idless-response-tagged-cut", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_route_terminal => ("detached-idless-response-route-terminal", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_route_conflict => ("detached-idless-response-route-conflict", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_response_route_unconfirmed => ("detached-idless-response-route-unconfirmed", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_idless_delta => ("detached-idless-delta", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_partial_final => ("detached-partial-final", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_complete_conflict => ("detached-complete-conflict", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_reused => ("detached-late-reused", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_two_launches => ("detached-late-two-launches", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_two_launches_turnless_start => ("detached-late-two-launches-turnless-start", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_monitor_refresh => ("detached-monitor-refresh", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_full_turnless => ("detached-full-turnless", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_full_legacy => ("detached-full-legacy", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_other_turn => ("detached-other-turn", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_nonterminal => ("detached-nonterminal", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_split_running => ("detached-split-running", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_split_running_prefix => ("detached-split-running-prefix", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late => ("detached-late", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_delta => ("detached-late-delta", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_no_locator => ("detached-late-no-locator", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_turnless => ("detached-late-turnless", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_successor => ("detached-late-successor", true),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_late_expired => ("detached-late-expired", false),
    detached_focused_codex_delta_is_bound_to_the_original_command_detached_capacity => ("detached-capacity", true),
}

#[test]
fn same_tag_loss_across_start_rejects_incomplete_output() {
    assert!(
        !codex_delta_locator_notice("detached-idless-response-tagged-repeat-delta-loss", false).0
    );
}

#[test]
fn same_tag_loss_across_start_finishes_unconfirmed_terminal() {
    assert!(
        !codex_delta_locator_notice(
            "detached-idless-response-tagged-repeat-terminal-loss",
            false
        )
        .0
    );
}

fn codex_delta_locator_notice(case: &str, expect_association: bool) -> (bool, bool, String) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let detached = case.starts_with("detached-");
    let idless = case.contains("idless");
    let launch_only = detached;
    let committed = launch_only || case == "received-delta";
    let turn = if committed {
        RegisteredLauncherTurn::committed_turn("received-launcher-output-delta")
    } else {
        EOCheckedTurn::start("registered-launcher-output-delta", true)
    };
    let command = if detached {
        DETACHED_COMMAND
    } else if committed {
        COMMITTED_COMMAND
    } else {
        COMMAND
    };
    let cwd = turn.record(|record| {
        record
            .engram
            .observed_source_root()
            .map(|root| root.root.clone())
            .unwrap_or_else(|| record.session.workdir.clone())
    });
    let (runtime, generation) = turn.record(|record| {
        let SessionRuntime::Codex(handle) = &record.runtime else {
            panic!("Codex fixture")
        };
        (
            handle.shared_session.as_ref().unwrap().runtime.clone(),
            record.active_turn_generation,
        )
    });
    let thread = "registered-launcher-delta-thread";
    let native_turn = "registered-launcher-delta-turn";
    let reused_loss = case == "detached-idless-response-reused-loss";
    let cut_mirror = case == "detached-idless-response-reused-cut-mirror";
    let distinct_command = case == "detached-idless-response-route-distinct-command";
    let prestart_loss = case == "detached-idless-response-tagged-prestart-loss";
    let repeated_delta_loss = case == "detached-idless-response-tagged-repeat-delta-loss";
    let repeated_terminal_loss = case == "detached-idless-response-tagged-repeat-terminal-loss";
    let reused_item = reused_loss || cut_mirror || distinct_command;
    runtime.sessions.lock().unwrap().insert(
        turn.session_id.clone(),
        SharedCodexSessionState {
            thread_id: Some(thread.to_owned()),
            turn_id: Some(
                if reused_item {
                    "older-launch"
                } else {
                    native_turn
                }
                .to_owned(),
            ),
            turn_started: true,
            active_turn_generation: Some(generation),
            ..SharedCodexSessionState::default()
        },
    );
    runtime
        .thread_sessions
        .lock()
        .unwrap()
        .insert(thread.to_owned(), turn.session_id.clone());
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let dispatch = |turn: &EOCheckedTurn, message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            &runtime.runtime_id,
            &pending,
            &runtime.sessions,
            &runtime.thread_sessions,
            &runtime.input_tx,
        )
        .unwrap();
    };
    let generation = if reused_item {
        let mut old = json!({"method":"item/started","params":{"threadId":thread,"turnId":"older-launch",
            "item":{"type":"commandExecution","id":KEY,"cwd":cwd,"command":command,"status":"inProgress"}}});
        if distinct_command {
            old["params"]["item"]["command"] = json!(format!("{command} --exact"));
        }
        dispatch(&turn, old.clone());
        old["method"] = json!("item/completed");
        old["params"]["item"]["status"] = json!("completed");
        old["params"]["item"]["exitCode"] = json!(0);
        dispatch(&turn, old);
        turn.record_mut(|r| r.active_turn_generation += 1);
        generation + 1
    } else {
        generation
    };
    let mixed = case.starts_with("detached-idless-response-");
    let turnless_end = case == "detached-idless-response-turnless-end";
    let tagged_start = case.starts_with("detached-idless-response-tagged");
    let route_pressure = case.starts_with("detached-idless-response-route-");
    let terminal_lost = distinct_command
        || repeated_terminal_loss
        || case == "detached-idless-response-route-unconfirmed";
    let buffered_end = !prestart_loss
        && (cut_mirror
            || route_pressure
            || case == "detached-idless-response-foreign-loss"
            || case == "detached-idless-response-buffered"
            || turnless_end
            || (tagged_start && !case.ends_with("-closed")));
    let closed_before_proof = mixed && case.ends_with("-closed");
    let mut rpc_id = None;
    if mixed {
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let session = sessions.get_mut(&turn.session_id).unwrap();
            session.turn_id = None;
            session.turn_started = false;
        }
        let mut wire = Vec::new();
        handle_shared_codex_start_turn(
            &mut wire,
            &pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            thread,
            None,
            CodexPromptCommand {
                active_turn_generation: generation,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: vec![],
                cwd: cwd.clone(),
                model: "gpt-5.4".into(),
                prompt: "Run the focused check".into(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .unwrap();
        let request: Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(request["method"], "turn/start");
        rpc_id = Some(request["id"].clone());
        dispatch(
            &turn,
            json!({"method":"turn/started","params":{"threadId":thread,"turn":{}}}),
        );
        let sessions = runtime.sessions.lock().unwrap();
        let session = &sessions[&turn.session_id];
        assert!(
            session.turn_started_before_response
                && session.turn_started
                && session.turn_id.is_none()
        );
    } else if idless {
        let (cancel, watchdog) = mpsc::channel();
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let s = sessions.get_mut(&turn.session_id).unwrap();
            s.turn_id = None;
            s.turn_started = false;
            s.pending_turn_start_request_id = Some("idless-start".into());
            s.turn_started_watchdog_cancel_tx = Some(cancel);
        }
        dispatch(
            &turn,
            json!({"method":"turn/started","params":{"threadId":thread,"turn":{}}}),
        );
        watchdog.try_recv().unwrap();
        let sessions = runtime.sessions.lock().unwrap();
        let s = &sessions[&turn.session_id];
        assert!(s.turn_started && s.turn_id.is_none() && s.pending_turn_start_request_id.is_none());
    }
    if case == "detached-capacity" || case.starts_with("detached-full-") {
        let fill_turn = if case == "detached-capacity" {
            "previous"
        } else {
            native_turn
        };
        {
            let mut shared = runtime.sessions.lock().unwrap();
            shared.get_mut(&turn.session_id).unwrap().turn_id = Some(fill_turn.into());
        }
        for n in 0..ENGRAM_TURN_CHECK_LIMIT {
            dispatch(
                &turn,
                json!({"method":"item/started", "params":{
                    "threadId":thread, "turnId":fill_turn, "item":{"type":"commandExecution",
                        "id":format!("lost-{n}"),"command":command,"cwd":cwd,"status":"inProgress"}
                }}),
            );
        }
        assert_eq!(
            turn.record(|r| r.pending_launcher_outputs.len()),
            ENGRAM_TURN_CHECK_LIMIT
        );
        let mut shared = runtime.sessions.lock().unwrap();
        let s = shared.get_mut(&turn.session_id).unwrap();
        if fill_turn != native_turn {
            clear_codex_turn_state(&mut s.turn_state);
            clear_shared_codex_turn_recorder_state(&mut s.recorder);
            s.turn_id = Some(native_turn.into());
        }
    }
    let mut start = json!({"method":"item/started", "params":{
        "threadId":thread, "turnId":native_turn,
        "item":{"type":"commandExecution", "id":KEY, "command":command, "cwd":cwd, "status":"inProgress"}
    }});
    if (idless && !tagged_start)
        || matches!(
            case,
            "detached-start-turnless" | "detached-both-turnless" | "detached-untagged-delta"
        )
    {
        start["params"].as_object_mut().unwrap().remove("turnId");
    }
    if mixed {
        let mut old = start.clone();
        old["params"]["turnId"] = json!("previous-turn");
        dispatch(&turn, old.clone());
        old["method"] = json!("item/completed");
        old["params"]["item"]["status"] = json!("completed");
        old["params"]["item"]["exitCode"] = json!(0);
        dispatch(&turn, old);
        assert!(turn.record(|r| r.pending_launcher_outputs.is_empty()));
        assert!(
            !runtime.sessions.lock().unwrap()[&turn.session_id]
                .recorder
                .command_messages
                .contains_key(KEY)
        );
    }
    if case == "detached-idless-response-late" {
        dispatch(
            &turn,
            json!({"method":"item/started","params":{"threadId":thread,"turnId":"routing-hint",
            "item":{"type":"commandExecution","id":"ordinary","command":"echo ready","cwd":cwd}}}),
        );
        assert!(runtime.sessions.lock().unwrap()[&turn.session_id].turn_id_provisional);
    }
    if repeated_delta_loss {
        dispatch(
            &turn,
            json!({"method":"item/commandExecution/outputDelta","params":{
                "threadId":thread, "turnId":native_turn, "itemId":KEY,
                "delta":"x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1)
            }}),
        );
    }
    if prestart_loss || repeated_terminal_loss {
        let mut terminal = start.clone();
        terminal["method"] = json!("item/completed");
        terminal["params"]["item"]["status"] = json!("completed");
        terminal["params"]["item"]["exitCode"] = json!(0);
        terminal["params"]["item"]["aggregatedOutput"] =
            json!("x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1));
        for n in 0..CODEX_DEFERRED_TERMINAL_LIMIT {
            terminal["params"]["turnId"] = json!(format!("foreign-{n}"));
            dispatch(&turn, terminal.clone());
        }
        terminal["params"]["turnId"] = json!(native_turn);
        dispatch(&turn, terminal);
    }
    // Original invocation and registration precede proof by more than the
    // replay tolerance; only the start and producer use this fixture clock.
    let delayed_proof = case == "detached-idless-response-tagged-delayed-proof";
    let earlier = (chrono::Utc::now()
        - chrono::Duration::seconds(ENGRAM_CARRIED_LAUNCH_SLACK_SECONDS + 10))
    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let old_clock = delayed_proof
        .then(|| TEST_ENGRAM_COMMAND_START_TIMING.with(|slot| slot.replace(Some((earlier, None)))));
    dispatch(&turn, start);
    let card = runtime.sessions.lock().unwrap()[&turn.session_id]
        .recorder
        .command_messages
        .get(KEY)
        .cloned();
    assert_eq!(card.is_none(), tagged_start);
    let mut original_card = card.unwrap_or_default();
    let recorder = turn.recorder();
    let fixture = if launch_only {
        RegisteredLauncherTurn::after_start_with_stage(
            turn,
            recorder,
            true,
            &["node", "--test", "scripts/test-launcher.test.mjs"],
            command,
        )
    } else {
        RegisteredLauncherTurn::after_start_with_input(turn, recorder, committed)
    };
    if let Some(previous) = old_clock {
        TEST_ENGRAM_COMMAND_START_TIMING.with(|slot| slot.replace(previous));
    }
    let original_runtime = fixture.turn.record(|record| record.runtime.clone());
    assert!(
        fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .all(|row| row.artifact.is_none()),
        "registration alone cannot associate a command"
    );
    let mut delta = json!({"method":"item/commandExecution/outputDelta", "params":{
        "threadId":thread, "turnId":native_turn, "itemId":KEY,
        "delta":format!("RUN {}\n", test_run_display_path(&fixture.directory))
    }});
    if (idless && !buffered_end && !tagged_start && !reused_loss)
        || case == "detached-untagged-delta"
    {
        delta["params"].as_object_mut().unwrap().remove("turnId");
    }
    if route_pressure {
        if case.ends_with("-conflict") {
            dispatch(&fixture.turn, delta.clone());
        }
        let mut foreign = delta.clone();
        foreign["params"]["delta"] = json!("progress\n");
        for n in 0..64 {
            foreign["params"]["turnId"] = json!(format!("other-{n}"));
            dispatch(&fixture.turn, foreign.clone());
        }
        if case.ends_with("-conflict") {
            delta["params"].as_object_mut().unwrap().remove("turnId");
            delta["params"]["delta"] = json!(format!(
                "RUN {}\n",
                fixture
                    .directory
                    .with_file_name(format!("test-{}", Uuid::new_v4()))
                    .display()
            ));
        } else {
            delta["params"]["delta"] = json!("");
        }
    }
    match case {
        "wrong-thread" => delta["params"]["threadId"] = json!("another-thread"),
        "wrong-turn" => delta["params"]["turnId"] = json!("another-turn"),
        "wrong-item" => delta["params"]["itemId"] = json!("another-item"),
        "missing-item" => {
            delta["params"].as_object_mut().unwrap().remove("itemId");
        }
        "detached-idless-response-tagged-many-deltas" => {
            let mut part = delta.clone();
            assert!(delta["params"]["delta"].as_str().unwrap().chars().count() > 64);
            for ch in delta["params"]["delta"].as_str().unwrap().chars() {
                part["params"]["delta"] = json!(ch.to_string());
                dispatch(&fixture.turn, part.clone());
            }
            delta["params"]["delta"] = json!("");
        }
        "detached-idless-response-tagged-prestart-loss"
        | "detached-idless-response-tagged-repeat-delta-loss" => {
            delta["params"]["delta"] = json!("x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1));
        }
        "detached-idless-response-foreign-loss" => {
            delta["params"]["turnId"] = json!("unrelated-turn");
            delta["params"]["delta"] = json!("x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1));
        }
        "detached-idless-response-tagged-cut" => {
            dispatch(&fixture.turn, delta.clone());
            delta["params"]["delta"] = json!("x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1));
        }
        "detached-idless-response-tagged-large-end" => delta["params"]["delta"] = json!(""),
        "partial" => delta["params"]["delta"] = json!("RUN "),
        "oversized" => delta["params"]["delta"] = json!("x".repeat(256 * 1024 + 1)),
        "cleared" => clear_codex_turn_state(
            &mut runtime
                .sessions
                .lock()
                .unwrap()
                .get_mut(&fixture.turn.session_id)
                .unwrap()
                .turn_state,
        ),
        "generation" => fixture
            .turn
            .record_mut(|record| record.active_turn_generation += 1),
        "runtime" => fixture
            .turn
            .record_mut(|record| record.runtime = SessionRuntime::None),
        "split"
        | "detached-split"
        | "detached-conflict"
        | "detached-conflict-final-valid"
        | "detached-split-running"
        | "detached-split-running-prefix"
        | "detached-foreign" => {
            if case == "detached-conflict-final-valid" {
                delta["params"]["delta"] = json!(format!(
                    "RUN {}\n",
                    fixture.directory.with_file_name("different").display()
                ));
            }
            let rest = delta["params"]["delta"].as_str().unwrap()[2..].to_owned();
            delta["params"]["delta"] = json!("RU");
            dispatch(&fixture.turn, delta.clone());
            if matches!(
                case,
                "detached-split-running" | "detached-split-running-prefix"
            ) {
                let snapshot = if case.ends_with("-prefix") {
                    format!(
                        "STARTED {}",
                        fixture.directory.with_file_name("test-abc").display()
                    )
                } else {
                    String::new()
                };
                dispatch(
                    &fixture.turn,
                    json!({"method":"item/completed", "params":{
                        "threadId":thread, "turnId":native_turn,
                        "item":{"type":"commandExecution","id":KEY,"command":command,
                            "status":"inProgress","aggregatedOutput":snapshot}
                    }}),
                );
            }
            delta["params"]["delta"] = json!(rest);
            if case == "detached-foreign" {
                delta["params"]["itemId"] = json!("other-item");
            }
        }
        "detached-partial-final" => {
            delta["params"]["delta"] = json!(format!(
                "RUN {}",
                fixture.directory.with_file_name("test-abc").display()
            ))
        }
        "detached-complete-conflict" => {
            delta["params"]["delta"] = json!(format!(
                "RUN {}",
                fixture
                    .directory
                    .with_file_name(format!("test-{}", Uuid::new_v4()))
                    .display()
            ))
        }
        "detached-late-delta" => delta["params"]["delta"] = json!("RU"),
        "detached-late"
        | "detached-late-turnless"
        | "detached-late-successor"
        | "detached-late-expired"
        | "detached-late-no-locator"
        | "detached-nonterminal"
        | "detached-late-reused"
        | "detached-late-two-launches"
        | "detached-late-two-launches-turnless-start"
        | "detached-start-turnless"
        | "detached-both-turnless"
        | "detached-full-turnless"
        | "detached-full-legacy"
        | "detached-idless-aggregate"
        | "detached-monitor-refresh"
        | "detached-other-turn" => delta["params"]["delta"] = json!(""),
        "matching"
        | "conflicting"
        | "running"
        | "received-delta"
        | "detached-idless-delta"
        | "detached-untagged-delta"
        | "detached-idless-response-late"
        | "detached-idless-response-tagged-delayed-proof"
        | "detached-idless-response-tagged-repeat-terminal-loss"
        | "detached-idless-response-tagged-conflicting-tail"
        | "detached-idless-response-reused-cut-mirror"
        | "detached-idless-response-route-distinct-command"
        | "detached-idless-response-reused-loss"
        | "detached-idless-response-route-terminal"
        | "detached-idless-response-route-conflict"
        | "detached-idless-response-route-unconfirmed"
        | "detached-idless-response-buffered"
        | "detached-idless-response-turnless-end"
        | "detached-idless-response-closed"
        | "detached-idless-response-tagged"
        | "detached-idless-response-tagged-closed"
        | "detached-capacity"
        | "detached-declined"
        | "detached-command-changed" => {}
        _ => panic!("unknown case {case}"),
    }
    dispatch(&fixture.turn, delta.clone());
    if case == "generation" {
        fixture
            .turn
            .record_mut(|record| record.active_turn_generation = generation);
    }
    if case == "runtime" {
        fixture
            .turn
            .record_mut(|record| record.runtime = original_runtime);
    }
    if case == "conflicting" {
        delta["params"]["delta"] = json!(format!(
            "RUN {}\n",
            fixture
                .directory
                .with_file_name(format!("test-{}", Uuid::new_v4()))
                .display()
        ));
        dispatch(&fixture.turn, delta);
    }
    let mut successor_preview = None;
    if launch_only {
        let locator = format!("STARTED {}", fixture.directory.display());
        let aggregate = match case {
            "detached-idless-response-tagged-conflicting-tail" => format!(
                "{}\nSTARTED {}",
                "x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1),
                fixture
                    .directory
                    .with_file_name(format!("test-{}", Uuid::new_v4()))
                    .display()
            ),
            "detached-idless-response-tagged-large-end"
            | "detached-idless-response-tagged-repeat-terminal-loss"
            | "detached-idless-response-route-distinct-command"
            | "detached-idless-response-route-unconfirmed" => {
                format!(
                    "{}\n{locator}",
                    "x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1)
                )
            }
            "detached-conflict" => format!(
                "STARTED {}",
                fixture.directory.with_file_name("different").display()
            ),
            "detached-late-turnless"
            | "detached-late-successor"
            | "detached-late-expired"
            | "detached-late"
            | "detached-conflict-final-valid"
            | "detached-start-turnless"
            | "detached-both-turnless"
            | "detached-late-reused"
            | "detached-late-two-launches"
            | "detached-late-two-launches-turnless-start"
            | "detached-partial-final"
            | "detached-complete-conflict"
            | "detached-full-turnless"
            | "detached-full-legacy"
            | "detached-idless-aggregate"
            | "detached-idless-response-route-terminal"
            | "detached-idless-response-foreign-loss"
            | "detached-idless-response-tagged-prestart-loss"
            | "detached-idless-response-tagged-repeat-delta-loss"
            | "detached-idless-response-reused-cut-mirror"
            | "detached-idless-response-reused-loss"
            | "detached-idless-response-route-conflict"
            | "detached-other-turn" => locator.clone(),
            _ => String::new(),
        };
        let mut end = json!({"method":"item/completed","params":{
            "threadId":thread, "turnId":native_turn, "item":{"type":"commandExecution","id":KEY,
                "command":command,"status":"completed","exitCode":0,"aggregatedOutput":aggregate}
        }});
        if let Some(id) = rpc_id {
            let mut early = end.clone();
            early["params"]["turnId"] = json!("other-turn");
            if reused_loss {
                early["params"]["item"]["aggregatedOutput"] =
                    json!("x".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 1));
            }
            if (terminal_lost && !repeated_terminal_loss) || reused_loss {
                for n in 1..CODEX_DEFERRED_TERMINAL_LIMIT {
                    let mut other = early.clone();
                    other["params"]["turnId"] = json!(format!("other-end-{n}"));
                    dispatch(&fixture.turn, other);
                }
            }
            dispatch(&fixture.turn, early.clone());
            if reused_loss {
                early["params"].as_object_mut().unwrap().remove("turnId");
                dispatch(&fixture.turn, early);
            }
            if cut_mirror {
                let mut stale = end.clone();
                stale["params"]["item"]["aggregatedOutput"] = json!("x".repeat(256 * 1024 + 1));
                dispatch(&fixture.turn, stale);
            }
            if buffered_end {
                if turnless_end {
                    end["params"].as_object_mut().unwrap().remove("turnId");
                }
                dispatch(&fixture.turn, end.clone());
            }
            assert_eq!(
                fixture.turn.record(|r| r.pending_launcher_outputs.len()),
                usize::from(!tagged_start)
            );
            assert_eq!(
                fixture.turn.state.codex_command_card_running(
                    &fixture.turn.session_id,
                    &original_card,
                    command
                ),
                !tagged_start
            );
            if closed_before_proof {
                dispatch(
                    &fixture.turn,
                    json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"status":"completed"}}}),
                );
                assert!(!runtime.sessions.lock().unwrap()[&fixture.turn.session_id].turn_started);
            }
            dispatch(
                &fixture.turn,
                json!({"id":id,"result":{"turn":{"id":native_turn}}}),
            );
            let guard = phase_sync::PollGuard::new();
            loop {
                let sessions = runtime.sessions.lock().unwrap();
                let shared = &sessions[&fixture.turn.session_id];
                let proven = if closed_before_proof {
                    assert!(
                        !shared.turn_started && shared.turn_id.is_none(),
                        "late proof reopened the turn"
                    );
                    shared.turn_state.launcher_output.contains_key(&(
                        thread.to_owned(),
                        CodexLauncherTurn::Native(native_turn.to_owned()),
                        KEY.to_owned(),
                    ))
                } else {
                    shared.turn_id.as_deref() == Some(native_turn)
                };
                drop(sessions);
                if proven {
                    break;
                }
                guard.wait("turn/start reply reconciles original launcher generation");
            }
            if tagged_start {
                original_card = fixture.turn.record(|r| {
                    let cards: Vec<_> = r
                        .session
                        .messages
                        .iter()
                        .filter_map(|message| match message {
                            Message::Command {
                                id, command: text, ..
                            } if text == command => Some(id.clone()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(cards.len(), 1, "only the proven start creates a card");
                    cards[0].clone()
                });
            }
            if buffered_end {
                assert_eq!(fixture.turn.record(|r| r.pending_launcher_outputs.len()), 0);
                assert_eq!(
                    fixture
                        .turn
                        .state
                        .inner
                        .lock()
                        .unwrap()
                        .test_run_observations
                        .values()
                        .any(|row| row
                            .artifact
                            .as_ref()
                            .is_some_and(|a| a.run_id == fixture.run_id)),
                    expect_association
                );
            }
            if !closed_before_proof {
                dispatch(
                    &fixture.turn,
                    json!({"method":"turn/completed","params":{
                        "threadId":thread,"turn":{"id":native_turn,"status":"completed"}
                    }}),
                );
            }
            assert!(!runtime.sessions.lock().unwrap()[&fixture.turn.session_id].turn_started);
            let mut foreign = end.clone();
            foreign["params"]["turnId"] = json!("foreign");
            dispatch(&fixture.turn, foreign);
            assert_eq!(
                fixture.turn.record(|r| r.pending_launcher_outputs.len()),
                usize::from(!buffered_end)
            );
            assert_eq!(
                fixture.turn.state.codex_command_card_running(
                    &fixture.turn.session_id,
                    &original_card,
                    command
                ),
                !buffered_end
            );
        } else if idless {
            end["params"].as_object_mut().unwrap().remove("turnId");
        }
        match case {
            "detached-declined" => end["params"]["item"]["status"] = json!("declined"),
            "detached-command-changed" => {
                let mut running = end.clone();
                running["params"]["item"]["status"] = json!("inProgress");
                running["params"]["item"]["aggregatedOutput"] = json!("original output");
                dispatch(&fixture.turn, running);
                let mut unrelated = end.clone();
                unrelated["params"]["item"]["command"] = json!(COMMITTED_COMMAND);
                unrelated["params"]["item"]["aggregatedOutput"] = json!("unrelated output");
                dispatch(&fixture.turn, unrelated);
                fixture.turn.record(|r| assert!(r.session.messages.iter().any(|m| matches!(m,
                    Message::Command { id, status: CommandStatus::Running, output, .. } if id == &original_card && output == "original output"))));
                assert_eq!(fixture.turn.record(|r| r.pending_launcher_outputs.len()), 1);
            }
            "detached-late"
            | "detached-late-delta"
            | "detached-late-turnless"
            | "detached-late-successor"
            | "detached-late-expired"
            | "detached-late-reused"
            | "detached-late-two-launches"
            | "detached-late-two-launches-turnless-start"
            | "detached-late-no-locator" => {
                let owner = {
                    let sessions = runtime.sessions.lock().unwrap();
                    SharedCodexTerminalIdentity::capture(
                        &fixture.turn.state,
                        &fixture.turn.session_id,
                        &RuntimeToken::Codex(runtime.runtime_id.clone()),
                        &sessions[&fixture.turn.session_id],
                    )
                    .unwrap()
                };
                dispatch(
                    &fixture.turn,
                    json!({"method":"turn/completed", "params":{
                        "threadId":thread, "turn":{"id":native_turn,"status":"completed"}
                    }}),
                );
                {
                    let mut sessions = runtime.sessions.lock().unwrap();
                    let session = sessions.get_mut(&fixture.turn.session_id).unwrap();
                    assert!(!session.turn_started && session.turn_id.is_none());
                    clear_codex_turn_state(&mut session.turn_state);
                    clear_shared_codex_turn_recorder_state(&mut session.recorder);
                }
                if case == "detached-late-delta" {
                    dispatch(
                        &fixture.turn,
                        json!({"method":"item/commandExecution/outputDelta", "params":{
                            "threadId":thread, "turnId":native_turn, "itemId":KEY,
                            "delta":format!("N {}\n", fixture.directory.display())
                        }}),
                    );
                }
                let mut foreign = end.clone();
                foreign["params"]["turnId"] = json!("other-turn");
                dispatch(&fixture.turn, foreign);
                assert_eq!(fixture.turn.record(|r| r.pending_launcher_outputs.len()), 1);
                if case == "detached-late-expired" {
                    let executions = fixture
                        .turn
                        .record(|r| r.pending_launcher_outputs.keys().cloned().collect());
                    let mut due = vec![SharedCodexCompletedTurnCleanup {
                        owner,
                        completed_turn_id: native_turn.into(),
                        due_at: std::time::Instant::now(),
                        launcher_outputs: Some((fixture.turn.state.clone(), executions)),
                    }];
                    assert!(run_due_shared_codex_completed_turn_cleanups(
                        &Arc::downgrade(&runtime.sessions),
                        &mut due
                    ));
                    fixture.turn.record(|r| {
                        assert!(r.session.messages.iter().any(|m| matches!(m,
                        Message::Command { id, status: CommandStatus::Error, output, .. }
                            if id == &original_card && output.contains("could not be confirmed"))))
                    });
                    assert!(
                        fixture
                            .turn
                            .record(|r| r.pending_launcher_outputs.is_empty())
                    );
                }
                if matches!(
                    case,
                    "detached-late-turnless"
                        | "detached-late-successor"
                        | "detached-late-reused"
                        | "detached-late-two-launches"
                        | "detached-late-two-launches-turnless-start"
                ) {
                    let two_launches = case.starts_with("detached-late-two-launches");
                    let reused = case == "detached-late-reused" || two_launches;
                    if reused {
                        fixture.turn.record_mut(|r| r.active_turn_generation += 1);
                        runtime
                            .sessions
                            .lock()
                            .unwrap()
                            .get_mut(&fixture.turn.session_id)
                            .unwrap()
                            .active_turn_generation = Some(generation + 1);
                    }
                    let successor_key = if reused { KEY } else { "new-command" };
                    dispatch(
                        &fixture.turn,
                        json!({"method":"turn/started","params":{
                            "threadId":thread, "turn":{"id":"successor"}
                        }}),
                    );
                    fixture
                        .turn
                        .record_mut(|r| r.session.status = SessionStatus::Active);
                    let successor_command = if two_launches {
                        command
                    } else {
                        "echo successor"
                    };
                    let mut start = json!({"method":"item/started","params":{
                        "threadId":thread, "turnId":"successor", "item":{"type":"commandExecution",
                            "id":successor_key, "command":successor_command,"cwd":cwd,"status":"inProgress"}
                    }});
                    if case.ends_with("-turnless-start") {
                        start["params"].as_object_mut().unwrap().remove("turnId");
                    }
                    dispatch(&fixture.turn, start);
                    if two_launches {
                        let state = &fixture.turn.state;
                        let session = &fixture.turn.session_id;
                        let second_card = runtime.sessions.lock().unwrap()[session]
                            .recorder
                            .command_messages[KEY]
                            .clone();
                        assert_ne!(second_card, original_card);
                        assert_eq!(fixture.turn.record(|r| r.pending_launcher_outputs.len()), 2);
                        let mut ambiguous = end.clone();
                        ambiguous["params"]
                            .as_object_mut()
                            .unwrap()
                            .remove("turnId");
                        dispatch(&fixture.turn, ambiguous.clone());
                        assert!(state.codex_command_card_running(session, &second_card, command));
                        assert!(state.codex_command_card_running(session, &original_card, command));
                        let second_id = format!("test-{}", Uuid::new_v4());
                        let second_dir = fixture.directory.with_file_name(&second_id);
                        fs::create_dir(&second_dir).unwrap();
                        for file in ["request.json", "results.json"] {
                            let mut data: Value = serde_json::from_slice(
                                &fs::read(fixture.directory.join(file)).unwrap(),
                            )
                            .unwrap();
                            data["runId"] = json!(second_id);
                            fs::write(second_dir.join(file), serde_json::to_vec(&data).unwrap())
                                .unwrap();
                        }
                        assert!(
                            state
                                .register_test_run(
                                    session,
                                    RegisterTestRunRequest {
                                        run_id: second_id.clone(),
                                        run_directory: test_run_display_path(&second_dir),
                                    }
                                )
                                .unwrap()
                                .registered
                        );
                        // A delayed original may falsely name the running successor.
                        // No terminal label alone can distinguish these two open launches.
                        let mut retagged = end.clone();
                        retagged["params"]["turnId"] = json!("successor");
                        let assert_open = || {
                            assert_eq!(
                                fixture.turn.record(|r| r.pending_launcher_outputs.len()),
                                2
                            );
                            assert!(state.codex_command_card_running(
                                session,
                                &second_card,
                                command
                            ));
                            assert!(state.codex_command_card_running(
                                session,
                                &original_card,
                                command
                            ));
                            assert!(
                                state
                                    .inner
                                    .lock()
                                    .unwrap()
                                    .test_run_observations
                                    .values()
                                    .all(|row| row.artifact.is_none())
                            );
                        };
                        dispatch(&fixture.turn, retagged.clone());
                        assert_open();
                        dispatch(
                            &fixture.turn,
                            json!({"method":"item/commandExecution/outputDelta","params":{
                                "threadId":thread, "turnId":"successor", "itemId":KEY, "delta":format!("RUN {}\n", second_dir.display())
                            }}),
                        );
                        dispatch(&fixture.turn, retagged);
                        assert_open();
                        let mut second_end = end.clone();
                        second_end["params"]["turnId"] = json!("successor");
                        second_end["params"]["item"]["aggregatedOutput"] =
                            json!(format!("STARTED {}", second_dir.display()));
                        dispatch(&fixture.turn, second_end);
                        assert!(state.codex_command_card_running(session, &original_card, command));
                        assert!(!state.codex_command_card_running(session, &second_card, command));
                        {
                            let inner = state.inner.lock().unwrap();
                            let row = inner
                                .test_run_observations
                                .values()
                                .find(|r| r.turn_generation == generation + 1 && r.launch_only)
                                .unwrap();
                            assert_eq!(row.artifact.as_ref().unwrap().run_id, second_id);
                        }
                        dispatch(&fixture.turn, ambiguous);
                        assert!(state.codex_command_card_running(session, &original_card, command));
                    } else if reused {
                        dispatch(
                            &fixture.turn,
                            json!({"method":"item/completed","params":{
                                "threadId":thread,"turnId":"successor","item":{"type":"commandExecution",
                                  "id":KEY,"command":"echo successor","status":"completed","exitCode":0,"aggregatedOutput":"successor"}
                            }}),
                        );
                        assert_eq!(fixture.turn.record(|r| r.pending_launcher_outputs.len()), 1);
                    } else {
                        successor_preview =
                            Some(fixture.turn.record(|r| r.session.preview.clone()));
                    }
                    if case.ends_with("-turnless") {
                        end["params"].as_object_mut().unwrap().remove("turnId");
                    } else if !reused {
                        end["params"]["turnId"] = json!("successor");
                    }
                }
            }
            "detached-both-turnless" | "detached-untagged-delta" | "detached-full-turnless" => {
                end["params"].as_object_mut().unwrap().remove("turnId");
            }
            "detached-full-legacy" => {
                dispatch(
                    &fixture.turn,
                    json!({"method":"turn/completed","params":{
                        "threadId":thread,"turn":{"id":native_turn,"status":"completed"}
                    }}),
                );
                let mut legacy = end["params"]["item"].clone();
                legacy["type"] = json!("CommandExecution");
                dispatch(
                    &fixture.turn,
                    json!({"method":"codex/event/item_completed","params":{
                        "conversationId":thread,"msg":{"turn_id":native_turn,"item":legacy}
                    }}),
                );
            }
            "detached-monitor-refresh" => {
                // Exercise the lock reacquisition after disk validation. The index can
                // already have performed the same projection during fixture registration.
                let state = &fixture.turn.state;
                let snapshot = {
                    let mut inner = state.inner.lock().unwrap();
                    let id = inner
                        .test_run_observations
                        .values()
                        .find(|r| r.launch_only)
                        .unwrap()
                        .execution_id
                        .clone();
                    inner
                        .test_run_observations
                        .update(&id, |row| {
                            row.summary.state = TestRunState::Running;
                            row.summary.unknown_reason = None;
                            row.summary.error = None;
                            row.clone()
                        })
                        .unwrap()
                };
                state.step_test_command_observation_persistence();
                let provenance = EngramObservationProvenance::Runtime {
                    token: RuntimeToken::Codex(runtime.runtime_id.clone()),
                    turn_generation: generation,
                };
                let artifact = TestRunObservedArtifact {
                    run_id: fixture.run_id.clone(),
                    run_directory: test_run_display_path(&fixture.directory),
                    request_identity: TestRunDisk::read(&fixture.directory, None)
                        .unwrap()
                        .request_identity,
                    terminal_digest: None,
                };
                let owner = Some(LauncherOutputOwner::CodexItem);
                let session = &fixture.turn.session_id;
                let current = || {
                    state
                        .inner
                        .lock()
                        .unwrap()
                        .test_run_observations
                        .get(&snapshot.execution_id)
                        .unwrap()
                        .clone()
                };
                assert_eq!(current().summary.state, TestRunState::Unknown);
                assert!(!state.attach_validated_command_artifact(
                    session,
                    &provenance,
                    snapshot.clone(),
                    Some(LauncherOutputOwner::Recorder),
                    artifact.clone()
                ));
                let mut different = snapshot.clone();
                different.turn_generation += 1;
                assert!(!state.attach_validated_command_artifact(
                    session,
                    &provenance,
                    different,
                    owner,
                    artifact.clone()
                ));
                assert!(current().artifact.is_none());
                assert!(state.attach_validated_command_artifact(
                    session,
                    &provenance,
                    snapshot.clone(),
                    owner,
                    artifact
                ));
                assert_eq!(current().summary.state, TestRunState::Unknown);
            }
            "detached-other-turn" => end["params"]["turnId"] = json!("other-turn"),
            "detached-nonterminal" => {
                let mut running = end.clone();
                running["params"]["item"]["status"] = json!("inProgress");
                running["params"]["item"]["aggregatedOutput"] = json!(locator);
                dispatch(&fixture.turn, running);
                assert!(
                    fixture
                        .turn
                        .record(|record| !record.pending_launcher_outputs.is_empty())
                );
            }
            _ => {}
        }
        dispatch(&fixture.turn, end.clone());
        if mixed
            || case.starts_with("detached-full-")
            || matches!(case, "detached-command-changed" | "detached-late-reused")
        {
            assert!(
                fixture.turn.record(|r| {
                    r.session.messages.iter().any(|m| {
                        matches!(m,
                Message::Command { id, status, output, .. } if id == &original_card
                    && if terminal_lost { *status == CommandStatus::Error && output.contains("could not be confirmed") }
                    else { *status == CommandStatus::Success })
                    })
                }),
                "{case}"
            );
        }
        // Provider delivery may repeat the terminal or send the legacy mirror.
        // Both representations preserve the original execution's disposition.
        dispatch(&fixture.turn, end.clone());
        let mut legacy_item = end["params"]["item"].clone();
        legacy_item["type"] = json!("CommandExecution");
        dispatch(
            &fixture.turn,
            json!({"method":"codex/event/item_completed", "params":{
                "conversationId":thread, "msg":{"turn_id":end["params"]["turnId"], "item":legacy_item}
            }}),
        );
    }
    if let Some(expected_preview) = successor_preview {
        fixture.turn.record(|r| {
            assert_eq!(r.session.preview, expected_preview);
            let activity = r.session.live_activity.as_ref().unwrap();
            assert_eq!(activity.command.as_deref(), Some("echo successor"));
            assert_eq!(activity.command_status, Some(CommandStatus::Running));
            assert!(r.session.messages.iter().any(|m| matches!(m, Message::Command {command: c, status: CommandStatus::Success, ..} if c == command)));
        });
    }
    let associated = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .any(|row| {
            row.artifact
                .as_ref()
                .is_some_and(|artifact| artifact.run_id == fixture.run_id)
        });
    if launch_only {
        assert!(
            fixture
                .turn
                .record(|record| record.engram.active_turn_checks.is_empty())
        );
        if idless {
            assert!(
                fixture
                    .turn
                    .record(|r| r.pending_launcher_outputs.is_empty())
            );
            if detached {
                let settlement = fixture.receive_until(true, None).1;
                if !expect_association {
                    assert!(matches!(
                        settlement,
                        EngramVerificationRecordSettlement::Unassociated { .. }
                    ));
                } else {
                    assert_eq!(
                        settlement,
                        EngramVerificationRecordSettlement::Settled,
                        "{case}"
                    );
                }
            }
        }
        if case.starts_with("detached-late") {
            assert!(
                fixture
                    .turn
                    .record(|r| r.pending_launcher_outputs.is_empty()),
                "{case}"
            );
            if case == "detached-late-no-locator" {
                let inner = fixture.turn.state.inner.lock().unwrap();
                assert!(
                    inner
                        .test_run_observations
                        .values()
                        .any(|row| row.launch_only
                            && row.summary.state == TestRunState::Unknown
                            && row.artifact.is_none())
                );
            }
            let (_, settlement) = fixture.receive_until(true, None);
            match case {
                "detached-late-turnless"
                | "detached-late-successor"
                | "detached-late"
                | "detached-late-reused"
                | "detached-late-two-launches"
                | "detached-late-two-launches-turnless-start"
                | "detached-late-delta" => {
                    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled)
                }
                _ => assert!(matches!(
                    settlement,
                    EngramVerificationRecordSettlement::Unassociated { .. }
                )),
            }
        }
        return (associated, false, String::new());
    }
    if committed {
        fixture.receive(true);
    } else if case != "running" {
        fixture.write_results("passed");
    }
    let request = fixture.turn.finish();
    fixture.wait_for_received_notices();
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &request);
    let (line, closed) = fixture.line();
    if !closed {
        assert!(line.contains(&fixture.run_id), "{line}");
    }
    if case == "running" {
        assert!(fixture.turn.record(|record| {
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|test| test.key == KEY)
        }));
        fixture.turn.begin("Run a successor check.");
        let mut recorder = fixture.turn.recorder();
        recorder
            .command_started("delta-successor", SIZE_TEST)
            .unwrap();
        assert!(
            fixture.turn.record(|record| record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == "delta-successor" && check.overlap_cause.is_some())),
            "a locator cannot end a still-running writer"
        );
    }
    (associated, closed, line)
}

#[test]
fn a_codex_delta_locator_preserves_running_writer_custody() {
    let (associated, closed, line) = codex_delta_locator_notice("running", true);
    assert!(
        associated && !closed && line.contains("still running"),
        "{line}"
    );
}

#[test]
fn a_codex_delta_locator_names_the_same_commands_received_verification() {
    let (associated, closed, line) = codex_delta_locator_notice("received-delta", true);
    assert!(
        associated
            && !closed
            && line.contains("Engram received")
            && line.contains("fedcba9876543210fedcba9876543210")
            && !line.contains("outcome Unknown"),
        "{line}"
    );
}

#[test]
fn a_received_registered_launcher_names_its_record_before_or_after_turn_close() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for late in [false, true] {
        for passed in [false, true] {
            let mut fixture = RegisteredLauncherTurn::committed();
            fixture.background_reply();
            if late {
                fixture.finish();
            }
            let receipt = fixture.receive(passed);
            if !late {
                fixture.finish();
            }
            let (line, closed) = fixture.line();
            assert!(
                !closed
                    && line.contains(&fixture.run_id)
                    && line.contains(&receipt.verifications[0].record_id)
                    && line.contains("Engram received")
                    && !line.contains("outcome Unknown"),
                "late={late} passed={passed}: {line}"
            );
            assert!(
                line.contains(if passed { "passed" } else { "failed" }),
                "{line}"
            );
            let prompt = fixture
                .turn
                .begin_prompt("Report the registered outcome.")
                .prompt;
            assert!(
                prompt.contains(&receipt.verifications[0].record_id)
                    && !prompt.contains("outcome Unknown"),
                "{prompt}"
            );
        }
    }
}

#[test]
fn a_received_record_does_not_associate_an_unrelated_launcher_or_hide_dirty_source() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for correlated in [false, true] {
        let mut fixture = RegisteredLauncherTurn::committed();
        if correlated {
            fixture.background_reply();
        }
        let receipt = fixture.receive(true);
        if correlated {
            let root = fixture
                .turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations[&fixture.run_id]
                .worktree
                .clone();
            fs::write(
                FsPath::new(&root).join("README.md"),
                "changed after verification\n",
            )
            .unwrap();
        }
        let (line, closed) = fixture.finish();
        // This named-root fixture has no provider end. The pre-existing
        // carry owner must keep its original writer/end-by-report custody;
        // a native receipt (correlated or otherwise) cannot end that process.
        assert!(
            !closed
                && fixture.turn.record(|record| record
                    .engram
                    .running_codex_tests
                    .iter()
                    .any(|test| test.key == KEY)
                    && record
                        .engram
                        .carried_checks
                        .iter()
                        .any(|carry| carry.check.key == KEY
                            && carry.ends_by_report
                            && carry.check.end.is_none())),
            "{line}"
        );
        assert_eq!(
            line.contains(&receipt.verifications[0].record_id),
            correlated,
            "{line}"
        );
        if correlated {
            assert!(
                line.contains("no current-input or ordinary-check credit"),
                "{line}"
            );
        }
        if !correlated {
            assert!(
                line.contains("relationship to this command is unconfirmed")
                    && !line.contains("correlated with this command")
                    && !line.contains("Engram received"),
                "{line}"
            );
        }
    }
}

#[test]
fn a_late_received_notice_preserves_other_warnings_and_an_in_flight_delivery() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let carried = fixture.turn.record_mut(|record| {
        record.engram.set_pending_source_root_line(format!(
            "{ENGRAM_CHECK_CREDIT_LINE_PREFIX} unrelated check remains Unknown"
        ));
        let carried = record.engram.pending_source_root_line.clone().unwrap();
        record.engram.source_root_line_delivery =
            Some((carried.clone(), record.active_turn_generation));
        carried
    });
    // The prompt in flight carries the other warning.
    assert!(
        carried.contains("unrelated check remains Unknown"),
        "{carried}"
    );
    let generation = fixture.turn.record(|record| record.active_turn_generation);
    let feedback_revision = fixture
        .turn
        .record(|record| record.engram.uncredited_feedback_revision);
    let receipt = fixture.receive(true);
    assert_eq!(
        fixture
            .turn
            .record(|record| record.engram.uncredited_feedback_revision),
        feedback_revision,
        "receipt presentation must not invalidate an in-flight other-command notice"
    );
    fixture
        .turn
        .state
        .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
    // The in-flight prompt carried the other warning, so its acceptance takes
    // that warning out unchanged; the settlement, on its own line, was not
    // carried and waits for the next prompt.
    let (line, closed) = fixture.line();
    assert!(
        !closed
            && line.contains(&receipt.verifications[0].record_id)
            && !line.contains("unrelated check remains Unknown"),
        "{line}"
    );
}

#[test]
fn a_received_notice_waits_for_durability_and_can_upgrade_on_the_next_settlement() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let before = fixture.line().0;
    let (tx, held_writer) = mpsc::channel();
    fixture.turn.state.persist_tx = tx;
    // This fence uses the fixture's frozen Engram clock, not the physical
    // clock advanced by the preceding Git work. Expire it in its own domain.
    let expired = fixture.turn.state.engram_budget_clock().now() - Duration::from_secs(1);
    let (receipt, settlement) = fixture.receive_until(true, Some(expired));
    assert!(matches!(
        settlement,
        EngramVerificationRecordSettlement::NotDurable { .. }
    ));
    assert_eq!(
        fixture.line().0,
        before,
        "a failed durability wait cannot consume the one-shot notice upgrade"
    );
    assert!(!before.contains(&receipt.verifications[0].record_id));
    drop(held_writer);
    let registration = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations[&fixture.run_id]
        .clone();
    let frozen = engram_verification_record_frozen(&fixture.directory, &fixture.run_id).unwrap();
    assert_eq!(
        fixture
            .turn
            .state
            .complete_engram_verification_record_until(
                &registration,
                &frozen.body,
                &receipt,
                std::time::Instant::now() + DEADLOCK_GUARD
            ),
        EngramVerificationRecordSettlement::Settled
    );
    fixture.wait_for_received_notices();
    assert!(
        fixture
            .line()
            .0
            .contains(&receipt.verifications[0].record_id)
    );
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled registered outcome.")
        .prompt;
    assert!(
        prompt.contains(&receipt.verifications[0].record_id),
        "{prompt}"
    );
}

#[test]
fn a_received_but_unsettled_record_cannot_upgrade_at_turn_close() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let receipt = fixture.receive_not_durable();
    let (line, closed) = fixture.finish();
    assert!(
        !closed
            && line.contains("correlated with")
            && !line.contains(&receipt.verifications[0].record_id),
        "{line}"
    );
    let registration = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations[&fixture.run_id]
        .clone();
    assert!(
        matches!(
            registration.verification_record,
            Some(TestRunVerificationAck::Received { .. })
        ),
        "turn close must not perform or renew receipt settlement"
    );
    let frozen = engram_verification_record_frozen(&fixture.directory, &fixture.run_id).unwrap();
    assert_eq!(
        fixture
            .turn
            .state
            .complete_engram_verification_record_until(
                &registration,
                &frozen.body,
                &receipt,
                std::time::Instant::now() + DEADLOCK_GUARD
            ),
        EngramVerificationRecordSettlement::Settled
    );
    fixture.wait_for_received_notices();
    let prompt = fixture
        .turn
        .begin_prompt("Report the now settled outcome.")
        .prompt;
    assert!(
        prompt.contains(&receipt.verifications[0].record_id),
        "{prompt}"
    );
}

#[test]
fn failed_optional_claim_reads_explain_only_existing_receipt_candidates() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for received in [false, true] {
        let mut fixture = RegisteredLauncherTurn::committed();
        fixture.background_reply();
        fixture.receive(true);
        fixture.finish();
        let (primary, binding) = {
            let inner = fixture.turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            (
                inner.engram_work_source_roots[0].clone(),
                inner.sessions[index].engram.work_binding.clone().unwrap(),
            )
        };
        let other = test_control_work_binding("failed-optional-receipt", 1);
        let held = EngramHeldClaims {
            items: [&binding, &other]
                .into_iter()
                .map(|binding| EngramHeldClaim {
                    work_id: binding.work_id.clone(),
                    short_ref: binding.work_id.clone(),
                    claim_id: binding.claim_id.clone(),
                    claim_fence: binding.claim_fence,
                    focused: false,
                    control_binding: Some(binding.clone()),
                })
                .collect(),
            omitted: 0,
        };
        fixture.turn.transport.register_named_root_run(&other);
        fixture.turn.transport.replace_held_claims([Ok(held)]);
        fixture
            .turn
            .state
            .name_engram_source_root(
                &fixture.turn.session_id,
                EngramSourceRootRequest {
                    work: other.work_id.clone(),
                    path: Some(Some(primary.root.clone())),
                },
            )
            .unwrap();
        fixture
            .turn
            .transport
            .enable_named_roots(&fixture.turn.session_id, &other);
        fixture
            .turn
            .transport
            .set_current_work_binding(Some(other.clone()));
        fixture.turn.begin("Observe the independent current claim.");
        fixture
            .turn
            .record_mut(|record| record.engram.pending_source_root_line = None);
        if !received {
            fixture
                .turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .update(&fixture.run_id, |run| run.verification_record = None);
        }
        fixture
            .turn
            .transport
            .replace_held_claims([Err(EngramTransportError::transport(
                "optional read unavailable",
            ))]);
        let mut recorder = fixture.turn.recorder();
        recorder
            .command_started_in(
                "optional-receipt-check",
                SIZE_TEST,
                Some(SIZE_TEST),
                Some(&primary.root),
            )
            .unwrap();
        fixture.turn.wait_for_other_root_notices();
        let line = fixture
            .turn
            .record(|record| record.engram.pending_source_root_line.clone());
        if received {
            let line = line
                .as_deref()
                .expect("an existing receipt gets a truthful unavailable explanation");
            assert!(
                line.contains("Named-root claim confirmation is unavailable")
                    && line.contains("held-claim read unavailable")
                    && line.contains("confirms no current-input or ordinary-check credit")
                    && !line.contains("Make that item")
                    && !line.contains("run it again"),
                "{line}"
            );
        } else {
            assert_eq!(
                line, None,
                "the original failed optional-read silence contract is preserved"
            );
        }
        assert_eq!(
            fixture
                .turn
                .record(|record| record.engram.active_turn_checks.len()),
            1
        );
        recorder
            .command_completed_with_exit(
                "optional-receipt-check",
                SIZE_TEST,
                "running 1 test\ntest result: ok. 1 passed",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
        fixture.turn.wait_for_snapshots();
        assert_ordinary_observation_has_no_native_credit(&fixture.turn, &fixture.turn.finish());
        let prompt = fixture
            .turn
            .begin_prompt("Report the current check.")
            .prompt;
        assert_eq!(
            prompt.contains("Named-root claim confirmation is unavailable"),
            received,
            "{prompt}"
        );
        assert!(!prompt.contains("Make that item"), "{prompt}");
    }
}

#[test]
fn received_notice_batch_expiry_is_typed_and_visible_without_rerun() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let receipt = fixture.receive(true);
    let expired = std::time::Instant::now() - Duration::from_secs(1);
    let state = fixture.turn.state.clone();
    TEST_RECEIVED_NOTICE_SOURCE_READ.lock().unwrap().insert(
        fixture.run_id.clone(),
        Box::new(move |deadline| {
            assert_eq!(
                deadline, expired,
                "the batch deadline cannot be renewed per candidate"
            );
            assert!(
                state.inner.is_not_held_by_current_thread_for_test(),
                "source reads cannot hold the shared state lock"
            );
        }),
    );
    let prepared = fixture
        .turn
        .state
        .prepare_registered_check_notices_until(&fixture.turn.session_id, expired);
    assert_eq!(prepared.len(), 1);
    let (lines, correlated) = {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        registered_check_notices_locked(&mut inner, index, &prepared)
    };
    assert_eq!(
        correlated.len(),
        1,
        "expiry cannot erase native correlation"
    );
    assert_eq!(lines.len(), 1);
    let line = &lines[0];
    assert!(
        line.contains(&receipt.verifications[0].record_id)
            && line.contains("confirmation is unavailable")
            && line.contains("deadline elapsed")
            && line.contains("confirms no current-input or ordinary-check credit")
            && !line.contains("unchanged input")
            && !line.contains("run it again")
            && !line.contains("Make that item"),
        "{line}"
    );
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &fixture.turn.finish());
}

#[test]
fn received_source_confirmation_is_owned_and_never_blocks_the_terminal_path() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for cancelled in [false, true] {
        let mut fixture = RegisteredLauncherTurn::committed();
        fixture.background_reply();
        let receipt = fixture.receive(true);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        *fixture
            .turn
            .state
            .capture_lifetime
            .before_capture
            .lock()
            .unwrap() = Some(Arc::new(move || {
            if std::thread::current().name() != Some("termal-received-launcher-notice") {
                return;
            }
            assert!(
                current_capture_cancellation().is_some(),
                "the proof inherits host cancellation"
            );
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(DEADLOCK_GUARD)
                .unwrap();
        }));
        // This is the real terminal close, intentionally without the fixture's
        // presentation wait. It must return while its optional worker is parked.
        let observation = fixture.turn.finish();
        assert_ordinary_observation_has_no_native_credit(&fixture.turn, &observation);
        entered_rx.recv_timeout(DEADLOCK_GUARD).unwrap();
        // The record settled while the launching turn was open, so the
        // settlement itself already named it; the close added its own
        // correlation fragment beside it.
        let before = fixture.line().0;
        assert!(
            before.contains("correlated with")
                && before
                    .matches(receipt.verifications[0].record_id.as_str())
                    .count()
                    == 1,
            "{before}"
        );
        assert!(
            fixture
                .turn
                .state
                .inner
                .is_not_held_by_current_thread_for_test()
        );
        assert!(
            fixture
                .turn
                .state
                .inner
                .lock()
                .unwrap()
                .find_session_index(&fixture.turn.session_id)
                .is_some(),
            "other runtime frames retain state access while source proof is parked"
        );
        if cancelled {
            fixture.turn.state.capture_lifetime.stop();
        }
        release_tx.send(()).unwrap();
        fixture.wait_for_received_notices();
        *fixture
            .turn
            .state
            .capture_lifetime
            .before_capture
            .lock()
            .unwrap() = None;
        if cancelled {
            assert_eq!(
                fixture.line().0,
                before,
                "shutdown cannot publish a queued proof"
            );
        } else {
            // The released proof finds the line already pending and adds
            // nothing: the next prompt names the record exactly once.
            assert_eq!(fixture.line().0, before);
            let prompt = fixture
                .turn
                .begin_prompt("Report the received outcome.")
                .prompt;
            assert_eq!(
                prompt
                    .matches(receipt.verifications[0].record_id.as_str())
                    .count(),
                1,
                "{prompt}"
            );
        }
    }
}

#[test]
fn an_unavailable_notice_source_confirms_only_the_historical_receipt() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let receipt = fixture.receive(true);
    let (line, closed) = fixture.finish();
    assert!(
        !closed
            && line.contains(&fixture.run_id)
            && line.contains(&receipt.verifications[0].record_id)
            && line.contains("no source observation")
            && line.contains("confirms no current-input or ordinary-check credit")
            && !line.contains("unchanged input")
            && !line.contains("outcome Unknown"),
        "{line}"
    );
    let prompt = fixture
        .turn
        .begin_prompt("Report only the historical registered outcome.")
        .prompt;
    assert!(
        prompt.contains(&receipt.verifications[0].record_id)
            && prompt.contains("no source observation")
            && prompt.contains("confirms no current-input or ordinary-check credit")
            && !prompt.contains("unchanged input")
            && !prompt.contains("Make that item"),
        "{prompt}"
    );
}

#[test]
fn received_notice_publication_never_renews_an_expired_notice_budget() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let receipt = fixture.receive(true);
    let mut prepared = fixture.turn.state.prepare_registered_check_notices_until(
        &fixture.turn.session_id,
        std::time::Instant::now() + phase_sync::BEYOND_DEADLOCK_GUARD,
    );
    // Deterministically model the interval between off-lock read and locked
    // publication, without a wall-clock sleep or a larger production bound.
    prepared[0].received.as_mut().unwrap().deadline =
        std::time::Instant::now() - Duration::from_secs(1);
    let (lines, _) = {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        registered_check_notices_locked(&mut inner, index, &prepared)
    };
    assert!(lines[0].contains(&receipt.verifications[0].record_id));
    assert!(lines[0].contains("deadline elapsed"));
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &fixture.turn.finish());
}

#[test]
fn received_notice_authority_steps_share_the_remaining_batch_time() {
    let maximum = ENGRAM_WORK_BINDING_COMMAND_TIMEOUT;
    let second = Duration::from_secs(1);
    // One clock reading, used only as a fixed point: every case below hands
    // the step its own `now`, so no result depends on how long the test runs.
    let now = std::time::Instant::now();
    // A deadline nearer than the maximum bounds the step.
    assert_eq!(
        received_notice_step_timeout(now, now + second, maximum),
        second
    );
    // A deadline that is reached or passed leaves nothing.
    assert_eq!(
        received_notice_step_timeout(now, now, maximum),
        Duration::ZERO
    );
    assert_eq!(
        received_notice_step_timeout(now + second, now, maximum),
        Duration::ZERO
    );
    // A deadline farther than the maximum is cut to the maximum.
    assert_eq!(
        received_notice_step_timeout(now, now + maximum + second, maximum),
        maximum
    );
}

#[test]
fn received_notice_other_root_read_cannot_restart_its_authority_deadline() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = RegisteredLauncherTurn::committed();
    let read = {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let mut other = inner.engram_work_source_roots[0].clone();
        other.work_id.push_str("-other");
        other.claim_id.push_str("-other");
        inner.engram_work_source_roots.push(other);
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        EngramOtherRootNoticeRead::capture(&inner, index).unwrap()
    };
    // One clock reading, used only as a fixed point. Each read below gets a
    // clock this test controls, so no outcome depends on how long it runs.
    let start = std::time::Instant::now();
    let second = Duration::from_secs(1);
    let before = fixture.turn.transport.held_claim_reads();
    assert!(matches!(
        read.read_with_clock(start, false, &|| start),
        Err(ReceivedNoticeSourceUnavailable::Deadline)
    ));
    assert_eq!(
        fixture.turn.transport.held_claim_reads(),
        before,
        "no authority process starts after expiry"
    );
    fixture
        .turn
        .transport
        .replace_held_claims([Ok(EngramHeldClaims {
            items: Vec::new(),
            omitted: 0,
        })]);
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = observed.clone();
    let state = fixture.turn.state.clone();
    fixture
        .turn
        .transport
        .on_next_held_claim_read(move |timeout| {
            assert!(timeout == ENGRAM_MIN_CALL_TIMEOUT, "{timeout:?}");
            assert!(
                state.inner.is_not_held_by_current_thread_for_test(),
                "authority reads cannot hold the shared state lock"
            );
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        });
    // A live deadline lets the read start. Its remaining second is below the
    // minimum call timeout, so the hook above also shows that the read is
    // given that minimum and not the shorter remainder.
    assert!(second < ENGRAM_MIN_CALL_TIMEOUT);
    assert!(
        read.read_with_clock(start + second, false, &|| start)
            .is_ok()
    );
    assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(fixture.turn.transport.held_claim_reads(), before + 1);
    // A deadline that passes while the held claims are read ends the read as
    // a deadline, even though the transport answered. The transport moves the
    // clock when it is asked, so a reading taken before the held claims are
    // read still lies ahead of the deadline and cannot produce this outcome.
    let transport_asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asked = transport_asked.clone();
    fixture.turn.transport.on_next_held_claim_read(move |_| {
        asked.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let passes_during_read = || {
        if transport_asked.load(std::sync::atomic::Ordering::SeqCst) {
            start + second
        } else {
            start
        }
    };
    assert!(matches!(
        read.read_with_clock(start + second, false, &passes_during_read),
        Err(ReceivedNoticeSourceUnavailable::Deadline)
    ));
    assert_eq!(fixture.turn.transport.held_claim_reads(), before + 2);
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .engram_work_source_roots
        .pop();
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &fixture.turn.finish());
}

#[test]
fn a_late_received_notice_reads_off_lock_after_durable_settlement() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = observed.clone();
    let state = fixture.turn.state.clone();
    let run_id = fixture.run_id.clone();
    let directory = fixture.directory.clone();
    TEST_RECEIVED_NOTICE_SOURCE_READ.lock().unwrap().insert(
        fixture.run_id.clone(),
        Box::new(move |deadline| {
            assert!(deadline > std::time::Instant::now());
            assert!(
                state.inner.is_not_held_by_current_thread_for_test(),
                "other sessions must retain access during a notice capture"
            );
            // The run's record is read after its association is durable and
            // before the Settled ack, which presents it in the same step.
            let inner = state.inner.lock().unwrap();
            assert!(
                matches!(
                    inner.test_run_registrations[&run_id].verification_record,
                    Some(TestRunVerificationAck::Received { .. })
                ),
                "the read precedes the Settled step"
            );
            drop(inner);
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        }),
    );
    let receipt = fixture.receive(true);
    assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
    let (line, _) = fixture.line();
    assert!(line.contains(&receipt.verifications[0].record_id), "{line}");
    assert!(
        matches!(
            fixture
                .turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations[&fixture.run_id]
                .verification_record,
            Some(TestRunVerificationAck::Settled { .. })
        ) && matches!(
            engram_verification_record_progress(&directory),
            Some(EngramVerificationRecordProgress::Settled { .. })
        ),
        "presentation comes with the durable settlement"
    );
}

fn assert_companion_root_reminder_keeps_placement_with_a_historical_receipt_case(case: &str) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let receipt = if case == "not-durable" {
        fixture.receive_not_durable()
    } else {
        fixture.receive(true)
    };
    fixture.finish();
    let (primary, binding) = {
        let inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        (
            inner.engram_work_source_roots[0].clone(),
            inner.sessions[index].engram.work_binding.clone().unwrap(),
        )
    };
    let other = test_control_work_binding("companion-notice", 1);
    let other_short_ref = "companion-item".to_owned();
    let held = EngramHeldClaims {
        items: [(&binding, &primary.short_ref), (&other, &other_short_ref)]
            .into_iter()
            .map(|(binding, short)| EngramHeldClaim {
                work_id: binding.work_id.clone(),
                short_ref: short.clone(),
                claim_id: binding.claim_id.clone(),
                claim_fence: binding.claim_fence,
                focused: false,
                control_binding: Some(binding.clone()),
            })
            .collect(),
        omitted: 0,
    };
    fixture.turn.transport.register_named_root_run(&other);
    fixture
        .turn
        .transport
        .replace_held_claims([Ok(held.clone())]);
    fixture
        .turn
        .state
        .name_engram_source_root(
            &fixture.turn.session_id,
            EngramSourceRootRequest {
                work: other.work_id.clone(),
                path: Some(Some(primary.root.clone())),
            },
        )
        .unwrap();
    if case == "primary-only" {
        fixture
            .turn
            .state
            .name_engram_source_root(
                &fixture.turn.session_id,
                EngramSourceRootRequest {
                    work: binding.work_id.clone(),
                    path: Some(Some(primary.root.clone())),
                },
            )
            .unwrap();
    }
    if case == "dirty" {
        fs::write(FsPath::new(&primary.root).join("README.md"), "changed\n").unwrap();
    }
    if case == "mirror-only" || case == "generation" {
        fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .update(&fixture.run_id, |run| {
                if case == "mirror-only" {
                    run.verification_record = None;
                } else {
                    run.named_root.as_mut().unwrap().generation += 1;
                }
            });
    }
    let mut held = held;
    if case == "binding" {
        held.items[0]
            .control_binding
            .as_mut()
            .unwrap()
            .work_revision += 1;
    }
    fixture.turn.transport.replace_held_claims([Ok(held)]);
    let selected = if case == "primary-only" {
        &binding
    } else {
        &other
    };
    // Naming changes the host association; this scripted ordinary service
    // also needs its canonical session selector moved to that association.
    // Otherwise it correctly refuses the closing observation before the
    // fixture's notice channel is sent.
    fixture
        .turn
        .transport
        .enable_named_roots(&fixture.turn.session_id, selected);
    fixture
        .turn
        .transport
        .set_current_work_binding(Some(selected.clone()));
    fixture.turn.begin("Check another item independently.");
    assert_eq!(
        fixture
            .turn
            .record(|record| record.engram.work_binding.clone()),
        Some(selected.clone())
    );
    assert_eq!(
        fixture
            .turn
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .bindings
            .get(&fixture.turn.session_id),
        Some(&selected.claim_id)
    );
    fixture
        .turn
        .record_mut(|record| record.engram.pending_source_root_line = None);
    let mut recorder = fixture.turn.recorder();
    recorder
        .command_started_in(
            "companion-check",
            SIZE_TEST,
            Some(SIZE_TEST),
            Some(&primary.root),
        )
        .unwrap();
    fixture.turn.wait_for_other_root_notices();
    let line = fixture.turn.record(|record| {
        record
            .engram
            .pending_source_root_line
            .clone()
            .unwrap_or_default()
    });
    assert!(line.contains("Make that item"), "{case}: {line}");
    if matches!(case, "received" | "dirty") {
        assert!(
            line.contains(&receipt.verifications[0].record_id),
            "{case}: {line}"
        );
    }
    if case == "not-durable" {
        assert!(
            !line.contains(&receipt.verifications[0].record_id),
            "{line}"
        );
    }
    assert!(
        fixture
            .turn
            .record(|record| record.engram.active_turn_checks.len() == 1),
        "primary admission is independent"
    );
    recorder
        .command_completed_with_exit(
            "companion-check",
            SIZE_TEST,
            "running 1 test\ntest result: ok. 1 passed",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    fixture.turn.wait_for_snapshots();
    assert_ordinary_observation_has_no_native_credit(&fixture.turn, &fixture.turn.finish());
    let prompt = fixture
        .turn
        .begin_prompt("Report the current check.")
        .prompt;
    assert!(prompt.contains("Make that item"), "{case}: {prompt}");
    if case == "not-durable" {
        assert!(
            !prompt.contains(&receipt.verifications[0].record_id),
            "{prompt}"
        );
    }
}

macro_rules! companion_root_reminder_cases {
    ($($name:ident => $case:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                assert_companion_root_reminder_keeps_placement_with_a_historical_receipt_case(
                    $case,
                );
            }
        )*
    };
}

companion_root_reminder_cases! {
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_received => "received",
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_not_durable => "not-durable",
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_primary_only => "primary-only",
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_dirty => "dirty",
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_mirror_only => "mirror-only",
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_generation => "generation",
    a_companion_root_reminder_keeps_placement_with_a_historical_receipt_binding => "binding",
}

#[test]
fn a_test_in_another_root_keeps_placement_with_the_bound_items_historical_receipt() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for received in [false, true] {
        let mut fixture = RegisteredLauncherTurn::committed();
        fixture.background_reply();
        let receipt = fixture.receive(true);
        fixture.finish();
        let (primary, binding) = {
            let inner = fixture.turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            (
                inner.engram_work_source_roots[0].clone(),
                inner.sessions[index].engram.work_binding.clone().unwrap(),
            )
        };
        if !received {
            fixture
                .turn
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_registrations
                .update(&fixture.run_id, |run| run.verification_record = None);
        }
        let other = test_control_work_binding("separate-companion-notice", 1);
        let other_root = fixture.turn.root.join(".worktrees").join("companion");
        run_git_test_command(
            &fixture.turn.root,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "companion",
                other_root.to_str().unwrap(),
            ],
        );
        let held = EngramHeldClaims {
            items: [&binding, &other]
                .into_iter()
                .map(|binding| EngramHeldClaim {
                    work_id: binding.work_id.clone(),
                    short_ref: binding.work_id.clone(),
                    claim_id: binding.claim_id.clone(),
                    claim_fence: binding.claim_fence,
                    focused: false,
                    control_binding: Some(binding.clone()),
                })
                .collect(),
            omitted: 0,
        };
        fixture.turn.transport.register_named_root_run(&other);
        fixture
            .turn
            .transport
            .replace_held_claims([Ok(held.clone())]);
        fixture
            .turn
            .state
            .name_engram_source_root(
                &fixture.turn.session_id,
                EngramSourceRootRequest {
                    work: other.work_id.clone(),
                    path: Some(Some(other_root.to_string_lossy().into_owned())),
                },
            )
            .unwrap();
        fixture
            .turn
            .state
            .name_engram_source_root(
                &fixture.turn.session_id,
                EngramSourceRootRequest {
                    work: binding.work_id.clone(),
                    path: Some(Some(primary.root.clone())),
                },
            )
            .unwrap();
        fixture.turn.transport.replace_held_claims([Ok(held)]);
        fixture
            .turn
            .begin("Observe another root without moving evidence.");
        fixture
            .turn
            .record_mut(|record| record.engram.pending_source_root_line = None);
        let mut recorder = fixture.turn.recorder();
        recorder
            .command_started_in(
                "separate-companion",
                SIZE_TEST,
                Some(SIZE_TEST),
                Some(other_root.to_str().unwrap()),
            )
            .unwrap();
        fixture.turn.wait_for_other_root_notices();
        let line = fixture.turn.record(|record| {
            record
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default()
        });
        assert!(line.contains("Make that item"), "{line}");
        assert_eq!(
            line.contains(&receipt.verifications[0].record_id),
            received,
            "{line}"
        );
        assert!(
            fixture
                .turn
                .record(|record| record.engram.active_turn_checks.is_empty()),
            "a receipt cannot admit an ordinary check from another root"
        );
        recorder
            .command_completed_with_exit(
                "separate-companion",
                SIZE_TEST,
                "running 1 test\ntest result: ok. 1 passed",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
        assert_ordinary_observation_has_no_native_credit(&fixture.turn, &fixture.turn.finish());
        let prompt = fixture
            .turn
            .begin_prompt("Report the unrelated check.")
            .prompt;
        assert!(prompt.contains("Make that item"), "{prompt}");
    }
}

fn registered_launcher_before_index(passed: bool, correlated: bool) {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    if correlated {
        fixture.background_reply();
    }
    if passed {
        fixture.write_results("passed");
    }
    fixture.assert_unindexed();
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    if correlated {
        assert!(
            !closed && !line.contains("closed with outcome Unknown"),
            "{line}"
        );
        assert!(
            line.contains(if passed { "passed" } else { "still running" }),
            "{line}"
        );
    } else {
        assert!(
            closed && line.contains("root") && line.contains("input"),
            "{line}"
        );
    }
    let results: Value =
        serde_json::from_slice(&fs::read(fixture.directory.join("results.json")).unwrap()).unwrap();
    assert_eq!(results["state"], if passed { "passed" } else { "running" });
    assert_eq!(results.get("ended").is_some(), passed);
}

#[test]
fn a_registered_live_launcher_is_pending_at_turn_end_before_the_index_catches_up() {
    registered_launcher_before_index(false, true);
}

#[test]
fn a_registered_passed_launcher_names_its_terminal_result_at_turn_end_before_the_index_catches_up()
{
    registered_launcher_before_index(true, true);
}

#[test]
fn a_registered_live_launcher_without_a_locator_is_disclosed_without_rerun_advice() {
    registered_launcher_before_index(false, false);
}

#[test]
fn a_registered_passed_launcher_without_a_locator_is_disclosed_without_rerun_advice() {
    registered_launcher_before_index(true, false);
}

#[test]
fn a_registered_failed_launcher_names_its_terminal_result_without_duplicating_it() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    fixture.write_results("failed");
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(line.contains("failed") && !closed, "{line}");
}

#[test]
fn a_registered_terminal_launcher_keeps_its_matching_retained_digest() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for terminal in ["passed", "failed"] {
        let mut fixture = RegisteredLauncherTurn::start();
        fixture.background_reply();
        fixture.write_results(terminal);
        fixture.turn.state.refresh_test_runs();
        let retained = fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .any(|row| {
                row.artifact.as_ref().is_some_and(|artifact| {
                    artifact.run_id == fixture.run_id && artifact.terminal_digest.is_some()
                })
            });
        assert!(retained);
        let (line, closed) = fixture.finish();
        fixture.assert_advice(&line);
        assert!(line.contains(terminal) && !closed, "{line}");
    }
}

#[test]
fn a_registered_launcher_running_card_without_a_nonterminal_exit_cannot_associate_output() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            COMMAND,
            &format!("RUN {}", test_run_display_path(&fixture.directory)),
            CommandStatus::Running,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let associated = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .any(|row| row.artifact.is_some());
    assert!(
        !associated,
        "a running transcript card alone cannot supply an artifact or end"
    );
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(closed && !line.contains("correlated with"), "{line}");
}

#[test]
fn a_non_launcher_running_reply_keeps_its_original_unfinished_observation_unchanged() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start("non-launcher-running-reply", true);
    let mut recorder = turn.recorder();
    recorder.command_started(KEY, SIZE_TEST).unwrap();
    turn.wait_for_snapshots();
    let before = turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(before.len(), 1);
    recorder
        .command_completed_with_exit(
            KEY,
            SIZE_TEST,
            &format!(
                "RUN {}",
                test_run_display_path(&turn.root.join("not-a-run"))
            ),
            CommandStatus::Running,
            EngramCommandExit::NotFinished,
        )
        .unwrap();
    let after = turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        after, before,
        "a non-launcher card still enters no artifact or end owner"
    );
    let open = turn.record(|record| {
        record
            .engram
            .active_turn_checks
            .iter()
            .any(|check| check.key == KEY && check.end.is_none())
    });
    assert!(open);
    assert!(!EngramHost::is_nonterminal_launcher_reply(
        SIZE_TEST,
        Some(EngramCommandExit::NotFinished)
    ));
}

#[test]
fn a_full_launcher_running_reply_preserves_the_prior_native_carry_path() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    const FULL: &str = "node scripts/test-launcher.mjs full";
    for named in [false, true] {
        let turn = if named {
            EOCheckedTurn::start_named("full-running-control")
        } else {
            EOCheckedTurn::start("full-running-control", true)
        };
        let mut recorder = turn.recorder();
        let cwd = turn.record(|record| {
            record
                .engram
                .observed_source_root()
                .map(|root| root.root.clone())
        });
        recorder
            .command_started_in(KEY, FULL, Some(FULL), cwd.as_deref())
            .unwrap();
        turn.wait_for_snapshots();
        let before = turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(before.len(), 1);
        recorder
            .command_completed_with_exit(
                KEY,
                FULL,
                &format!(
                    "RUN {}",
                    test_run_display_path(&turn.root.join("not-a-run"))
                ),
                CommandStatus::Running,
                EngramCommandExit::NotFinished,
            )
            .unwrap();
        let after = turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .values()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            after, before,
            "full Running replies stay outside the launch-result path"
        );
        let open = turn.record(|record| {
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == KEY && check.end.is_none())
        });
        assert!(open);
        let observation = turn.finish();
        assert_ordinary_observation_has_no_native_credit(&turn, &observation);
        let (running, carried) = turn.record(|record| {
            (
                record
                    .engram
                    .running_codex_tests
                    .iter()
                    .any(|test| test.key == KEY),
                record
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carry| carry.check.key == KEY && carry.ends_by_report),
            )
        });
        assert!(running, "the original process remains a possible writer");
        assert_eq!(
            carried, named,
            "only the prior named-root native carry is eligible"
        );
        assert!(!EngramHost::is_nonterminal_launcher_reply(
            FULL,
            Some(EngramCommandExit::NotFinished)
        ));
    }
}

#[test]
fn a_non_launcher_closure_keeps_its_original_advice_at_each_boundary() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let command = EngramHost::recognized_check(SIZE_TEST).unwrap();
    for boundary in ["turn-end", "next-start"] {
        let turn = EOCheckedTurn::start("non-launcher-closure", true);
        let mut recorder = turn.recorder();
        recorder.command_started(KEY, SIZE_TEST).unwrap();
        turn.wait_for_snapshots();
        if boundary == "turn-end" {
            let _ = turn.finish();
        } else {
            turn.record_mut(EngramHost::turn_prompt_composing);
        }
        let line = turn.record(|record| {
            record
                .engram
                .pending_source_root_line
                .clone()
                .unwrap_or_default()
        });
        assert!(
            line.contains("run it again to record it"),
            "{boundary}: {line}"
        );
        assert!(
            !line.contains("registered launcher runs"),
            "{boundary}: {line}"
        );
    }
    for line in [
        engram_closed_unended_carry_line(&command, "runtime cleared"),
        engram_reported_end_lost_to_restart_line(&command, false),
        engram_reported_end_lost_to_restart_line(&command, true),
        engram_late_end_line(&command, SIZE_TEST, Some(EngramCommandExit::Code(0))),
    ] {
        assert!(line.contains("again to record it"), "{line}");
        assert!(!line.contains("registered launcher runs"), "{line}");
    }
}

#[test]
fn a_nonterminal_launcher_reply_preserves_the_closure_for_the_real_end_once() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    let (_, closed) = fixture.finish();
    assert!(closed);
    fixture
        .turn
        .record_mut(|record| record.engram.pending_source_root_line = None);
    let output = format!("RUN {}", test_run_display_path(&fixture.directory));
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            COMMAND,
            &output,
            CommandStatus::Running,
            EngramCommandExit::NotFinished,
        )
        .unwrap();
    let (line, closed) = fixture.line();
    assert!(closed && !line.contains("an end ("), "{line}");
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            COMMAND,
            &output,
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let (line, closed) = fixture.line();
    assert!(!closed && line.contains("an end (exit code 0)"), "{line}");
    assert!(!line.contains("run the check again"), "{line}");
    fixture
        .turn
        .record_mut(|record| record.engram.pending_source_root_line = None);
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            COMMAND,
            &output,
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let (line, closed) = fixture.line();
    assert!(
        !closed && !line.contains("an end ("),
        "the real end is told exactly once: {line}"
    );
}

#[test]
fn a_carried_launchers_eviction_and_settings_advice_cannot_invite_a_duplicate() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture =
        RegisteredLauncherTurn::with_turn(EOCheckedTurn::start_named("carried-launcher-advice"));
    fixture.background_reply();
    let (line, _) = fixture.finish();
    fixture.assert_advice(&line);
    let lines = fixture.turn.record(|record| {
        let carried = record
            .engram
            .carried_checks
            .iter()
            .find(|carry| carry.check.key == KEY)
            .unwrap();
        [
            carried.refusal_line("carried capacity exceeded"),
            carried.association_reset_line("settings changed"),
        ]
    });
    for line in lines {
        assert!(
            line.contains("registered launcher runs") && line.contains("rerun only if none"),
            "{line}"
        );
        assert!(
            !line.contains("Run the test again") && !line.contains("run it again"),
            "{line}"
        );
    }
    let turn = EOCheckedTurn::start_named("carried-non-launcher-advice");
    let mut recorder = turn.recorder();
    let cwd = turn.record(|record| {
        record
            .engram
            .observed_source_root()
            .map(|root| root.root.clone())
    });
    recorder
        .command_started_in(KEY, SIZE_TEST, Some(SIZE_TEST), cwd.as_deref())
        .unwrap();
    turn.wait_for_snapshots();
    let _ = turn.finish();
    let lines = turn.record(|record| {
        let carried = record
            .engram
            .carried_checks
            .iter()
            .find(|carry| carry.check.key == KEY)
            .unwrap();
        [
            carried.refusal_line("carried capacity exceeded"),
            carried.association_reset_line("settings changed"),
        ]
    });
    assert!(lines[0].contains("Run the test again once it has ended"));
    assert!(lines[1].contains("run it again once the new settings apply"));
    assert!(
        lines
            .iter()
            .all(|line| !line.contains("registered launcher runs"))
    );
}

#[test]
fn a_registered_live_launcher_keeps_codex_writer_bookkeeping_and_successor_overlap() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(!closed);
    let running = fixture.turn.record(|record| {
        record
            .engram
            .running_codex_tests
            .iter()
            .any(|test| test.key == KEY)
    });
    assert!(running, "refusing carry evidence cannot end the process");
    fixture.turn.begin("Run a successor check.");
    let mut recorder = fixture.turn.recorder();
    recorder.command_started("successor", SIZE_TEST).unwrap();
    let overlap = fixture.turn.record(|record| {
        record
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == "successor")
            .map(|check| check.overlap_cause.clone())
    });
    assert!(
        overlap.is_some_and(|cause| cause.is_some()),
        "the original process can still write"
    );
}

#[test]
fn a_registered_live_launcher_in_a_named_root_keeps_native_reported_end_custody() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture =
        RegisteredLauncherTurn::with_turn(EOCheckedTurn::start_named("registered-named-carry"));
    fixture.background_reply();
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(!closed, "{line}");
    let (running, carried) = fixture.turn.record(|record| {
        (
            record
                .engram
                .running_codex_tests
                .iter()
                .any(|test| test.key == KEY),
            record.engram.carried_checks.iter().any(|carry| {
                carry.check.key == KEY && carry.ends_by_report && carry.check.end.is_none()
            }),
        )
    });
    assert!(
        running && carried,
        "registered advice cannot replace native late-end custody"
    );
}

#[test]
fn a_registered_launcher_on_each_terminal_path_keeps_its_exact_run_notice() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for terminal in ["failed", "cancelled", "exit", "marked", "atomic"] {
        let mut fixture = RegisteredLauncherTurn::start();
        fixture.background_reply();
        let (token, generation) = fixture.turn.record(|record| {
            (
                record.runtime.runtime_token().unwrap(),
                record.active_turn_generation,
            )
        });
        let state = &fixture.turn.state;
        let session = &fixture.turn.session_id;
        match terminal {
            "failed" => state
                .fail_turn_if_runtime_matches(session, &token, "provider failed")
                .unwrap(),
            "cancelled" => {
                state.stop_session(session).unwrap();
            }
            "exit" => state
                .handle_runtime_exit_if_matches(session, &token, None)
                .unwrap(),
            "marked" => state
                .mark_turn_error_if_runtime_matches(session, &token, "provider failed")
                .unwrap(),
            _ => {
                assert!(
                    state
                        .fail_turn_if_runtime_matches_or_missing(
                            session,
                            &token,
                            generation,
                            "provider failed"
                        )
                        .unwrap()
                );
            }
        }
        let (line, closed) = fixture.line();
        fixture.assert_advice(&line);
        assert!(
            line.contains("still running") && !closed,
            "{terminal}: {line}"
        );
    }
}

#[test]
fn a_registered_launcher_in_a_named_root_never_gets_unconditional_rerun_advice_on_terminal_close() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for correlated in [true, false] {
        for terminal in ["failed", "cancelled", "exit", "marked", "atomic"] {
            let mut fixture = RegisteredLauncherTurn::with_turn(EOCheckedTurn::start_named(
                "registered-named-close",
            ));
            if correlated {
                fixture.background_reply();
            }
            let (token, generation) = fixture.turn.record(|record| {
                (
                    record.runtime.runtime_token().unwrap(),
                    record.active_turn_generation,
                )
            });
            let state = &fixture.turn.state;
            let session = &fixture.turn.session_id;
            match terminal {
                "failed" => state
                    .fail_turn_if_runtime_matches(session, &token, "provider failed")
                    .unwrap(),
                "cancelled" => {
                    state.stop_session(session).unwrap();
                }
                "exit" => state
                    .handle_runtime_exit_if_matches(session, &token, None)
                    .unwrap(),
                "marked" => state
                    .mark_turn_error_if_runtime_matches(session, &token, "provider failed")
                    .unwrap(),
                _ => {
                    assert!(
                        state
                            .fail_turn_if_runtime_matches_or_missing(
                                session,
                                &token,
                                generation,
                                "provider failed"
                            )
                            .unwrap()
                    );
                }
            }
            let (line, _) = fixture.line();
            fixture.assert_advice(&line);
            if correlated {
                assert!(line.contains("still running"), "{terminal}: {line}");
            } else {
                assert!(
                    line.contains("registered") && line.contains("root") && line.contains("input"),
                    "{terminal}: {line}"
                );
            }
            let results: Value =
                serde_json::from_slice(&fs::read(fixture.directory.join("results.json")).unwrap())
                    .unwrap();
            assert_eq!(
                results["state"], "running",
                "a provider clear cannot end the launcher run"
            );
        }
    }
}

#[test]
fn a_registered_launcher_runtime_gone_restart_and_late_end_wording_never_invites_a_duplicate() {
    let command = EngramHost::recognized_check(COMMAND).unwrap();
    for line in [
        engram_closed_unended_carry_line(&command, "runtime cleared"),
        engram_reported_end_lost_to_restart_line(&command, false),
        engram_reported_end_lost_to_restart_line(&command, true),
        engram_late_end_line(&command, COMMAND, Some(EngramCommandExit::Code(0))),
    ] {
        assert!(
            line.contains("registered launcher runs") && line.contains("rerun only if none"),
            "{line}"
        );
        assert!(
            !line.contains("run it again") && !line.contains("run the check again"),
            "{line}"
        );
    }
}

#[test]
fn a_registered_launcher_with_a_dead_writer_keeps_honest_unknown_closure() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    // A reaped child supplies a real, inspectable dead pid on every platform.
    // An out-of-range pid cannot establish process death on Unix.
    let dead_writer = test_exit_success_child();
    fs::write(
        fixture.directory.join("results.json"),
        serde_json::to_vec(&json!({
            "runId": fixture.run_id, "state": "running", "started": fixture.started,
            "pid": dead_writer.id(), "heartbeat": { "at": "1970-01-01T00:00:00Z", "everyMs": 1000 },
            "stages": [{ "name": "focused", "state": "running" }],
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        TestRunDisk::read(&fixture.directory, None)
            .unwrap()
            .state(&test_run_process_writer_may_be_alive),
        TestRunState::Unknown
    );
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(closed && !line.contains("correlated with"), "{line}");
}

#[test]
fn a_registered_launcher_with_a_line_key_cannot_claim_exact_correlation() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    fixture.turn.record_mut(|record| {
        record
            .engram
            .active_turn_checks
            .iter_mut()
            .find(|check| check.key == KEY)
            .unwrap()
            .keyed_by_line = true
    });
    let prepared = fixture
        .turn
        .state
        .prepare_registered_check_notices(&fixture.turn.session_id);
    assert_eq!(prepared.len(), 1);
    assert!(prepared[0].observation.is_none());
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(closed && !line.contains("correlated with"), "{line}");
}

#[test]
fn a_registered_launcher_with_a_replaced_request_keeps_honest_unknown_closure() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    let path = fixture.directory.join("request.json");
    let mut request: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    request["owner"] = json!("another-session");
    fs::write(path, serde_json::to_vec(&request).unwrap()).unwrap();
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(closed && !line.contains("correlated with"), "{line}");
}

#[test]
fn a_registered_launcher_with_a_changed_terminal_digest_keeps_honest_unknown_closure() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    fixture.write_results("passed");
    fixture.turn.state.refresh_test_runs();
    let retained = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .any(|row| {
            row.artifact
                .as_ref()
                .is_some_and(|artifact| artifact.terminal_digest.is_some())
        });
    assert!(
        retained,
        "the existing owner retained the exact terminal digest"
    );
    fixture.write_results("failed");
    let (line, closed) = fixture.finish();
    fixture.assert_advice(&line);
    assert!(closed && !line.contains("correlated with"), "{line}");
}

#[test]
fn a_registered_launcher_locator_cannot_be_borrowed_by_a_same_key_successor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::start();
    fixture.background_reply();
    fixture.write_results("passed");
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            COMMAND,
            &format!("RUN {}", test_run_display_path(&fixture.directory)),
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    fixture.recorder.command_started(KEY, COMMAND).unwrap();
    fixture.turn.wait_for_snapshots();
    let prepared = fixture
        .turn
        .state
        .prepare_registered_check_notices(&fixture.turn.session_id);
    assert_eq!(
        prepared.len(),
        2,
        "preparation retains the completed check and its successor"
    );
    let completed = prepared
        .iter()
        .find(|notice| notice.check.end.is_some())
        .unwrap();
    let successor = prepared
        .iter()
        .find(|notice| notice.check.end.is_none())
        .unwrap();
    assert_ne!(completed.check.sequence, successor.check.sequence);
    assert!(
        completed.observation.is_some(),
        "the original invocation retains its locator"
    );
    assert!(
        successor.observation.is_none(),
        "the previous start's locator is not this invocation's"
    );
    let _ = fixture.turn.finish();
    let (line, closed) = fixture.line();
    fixture.assert_advice(&line);
    assert!(closed && !line.contains("correlated with"), "{line}");
}

#[test]
fn a_registered_launcher_preparation_rejects_changed_generation_runtime_and_owner_rows() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for change in ["generation", "runtime", "registration", "observation"] {
        let mut fixture = RegisteredLauncherTurn::start();
        fixture.background_reply();
        let prepared = fixture
            .turn
            .state
            .prepare_registered_check_notices(&fixture.turn.session_id);
        assert_eq!(prepared.len(), 1);
        let (lines, correlated) = {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
            match change {
                "generation" => inner.sessions[index].active_turn_generation += 1,
                "runtime" => inner.sessions[index].runtime = SessionRuntime::None,
                "registration" => {
                    inner.test_run_registrations.remove(&fixture.run_id);
                }
                _ => {
                    inner
                        .test_run_observations
                        .remove(&prepared[0].observation.as_ref().unwrap().execution_id);
                }
            }
            registered_check_notices_locked(&mut inner, index, &prepared)
        };
        assert!(correlated.is_empty(), "{change}");
        assert!(
            !lines.iter().any(|line| line.contains("correlated with")),
            "{change}"
        );
    }
}

#[test]
fn a_failed_runs_record_settling_after_its_turn_closed_reaches_the_very_next_turn() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    // The run's notice is still pending, or was already delivered, when the
    // record settles. Either way the turn opened right after the Settled ack
    // carries the record.
    for delivered in [false, true] {
        let mut fixture = RegisteredLauncherTurn::committed();
        fixture.background_reply();
        fixture.finish();
        if delivered {
            // The run's own notice reaches a prompt, which the runtime accepts.
            let carried = fixture.turn.begin_prompt("Carry on.").prompt;
            assert!(carried.contains(&fixture.run_id), "{carried}");
            let generation = fixture.turn.record(|record| record.active_turn_generation);
            fixture
                .turn
                .state
                .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
            assert!(
                !fixture.line().0.contains(&fixture.run_id),
                "the delivered notice left the pending lines"
            );
            fixture.turn.end();
        } else {
            assert!(
                fixture.line().0.contains(&fixture.run_id),
                "the run's notice is still pending"
            );
        }
        let receipt = fixture.receive(false);
        // Settlement itself put the line in place: no worker is left to
        // publish it, so no turn can open before it.
        assert!(
            !fixture
                .turn
                .state
                .capture_lifetime
                .state
                .lock()
                .unwrap()
                .workers
                .iter()
                .any(|worker| worker.thread.thread().name()
                    == Some("termal-received-launcher-notice")),
            "delivered={delivered}: no received-notice worker"
        );
        let prompt = fixture
            .turn
            .begin_prompt("Report the settled outcome.")
            .prompt;
        // The record is named exactly once, on its own settled line beside
        // any pending fragment of the run.
        assert!(
            prompt.contains(&fixture.run_id)
                && prompt
                    .matches(receipt.verifications[0].record_id.as_str())
                    .count()
                    == 1
                && prompt.contains("failed"),
            "delivered={delivered}: {prompt}"
        );
        // Once delivered, it does not come back.
        let generation = fixture.turn.record(|record| record.active_turn_generation);
        fixture
            .turn
            .state
            .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
        assert!(
            !fixture
                .line()
                .0
                .contains(&receipt.verifications[0].record_id),
            "delivered={delivered}: {}",
            fixture.line().0
        );
    }
}

#[test]
fn a_foreground_failed_run_settling_inside_its_own_turn_reaches_the_next_turn() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    // A foreground launcher run: it ends inside the turn, and its reply
    // carries the run's locator, so its check ends with the run attached.
    fixture.write_results("failed");
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            &fixture.command.clone(),
            &format!("RUN {}", test_run_display_path(&fixture.directory)),
            CommandStatus::Error,
            EngramCommandExit::Code(1),
        )
        .unwrap();
    fixture.turn.wait_for_snapshots();
    assert!(
        fixture.turn.record(|record| record
            .engram
            .active_turn_checks
            .iter()
            .all(|check| check.key != KEY || check.end.is_some())),
        "the foreground check ended inside its turn"
    );
    // The record settles while that turn is still open.
    let receipt = fixture.receive(false);
    fixture.turn.finish();
    fixture.wait_for_received_notices();
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled outcome.")
        .prompt;
    assert!(
        prompt.contains(&fixture.run_id)
            && prompt
                .matches(receipt.verifications[0].record_id.as_str())
                .count()
                == 1
            && prompt.contains("failed"),
        "{prompt}"
    );
}

#[test]
fn a_settlement_confirmed_durable_after_its_deadline_still_reaches_the_next_turn() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    // The run's own notice was delivered, so no close is left to tell the
    // settlement: only the settlement step can.
    let carried = fixture.turn.begin_prompt("Carry on.").prompt;
    assert!(carried.contains(&fixture.run_id), "{carried}");
    let generation = fixture.turn.record(|record| record.active_turn_generation);
    fixture
        .turn
        .state
        .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
    fixture.turn.end();
    // Durability is confirmed after the settlement's deadline: with no
    // persistence worker the fence saves synchronously and succeeds, whatever
    // the deadline. No clock is waited on.
    let original_writer = fixture.turn.state.persist_tx.clone();
    let (closed_tx, closed_rx) = mpsc::channel();
    drop(closed_rx);
    fixture.turn.state.persist_tx = closed_tx;
    let expired = fixture.turn.state.engram_budget_clock().now() - Duration::from_secs(1);
    let (receipt, settlement) = fixture.receive_until(false, Some(expired));
    fixture.turn.state.persist_tx = original_writer;
    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled);
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled outcome.")
        .prompt;
    assert!(
        prompt
            .matches(receipt.verifications[0].record_id.as_str())
            .count()
            == 1
            && prompt.contains("failed"),
        "{prompt}"
    );
}

#[test]
fn the_turn_close_worker_never_repeats_a_settlement_already_delivered() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    // The record settles while its launching turn is open: the settlement
    // step presents it, and the turn close then schedules its own worker.
    let receipt = fixture.receive(false);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    *fixture
        .turn
        .state
        .capture_lifetime
        .before_capture
        .lock()
        .unwrap() = Some(Arc::new(move || {
        if std::thread::current().name() != Some("termal-received-launcher-notice") {
            return;
        }
        entered_tx.send(()).unwrap();
        release_rx
            .lock()
            .unwrap()
            .recv_timeout(DEADLOCK_GUARD)
            .unwrap();
    }));
    fixture.turn.finish();
    entered_rx.recv_timeout(DEADLOCK_GUARD).unwrap();
    // The next prompt carries the settlement and is accepted while the close
    // worker is still parked.
    let prompt = fixture.turn.begin_prompt("Carry on.").prompt;
    assert_eq!(
        prompt
            .matches(receipt.verifications[0].record_id.as_str())
            .count(),
        1,
        "{prompt}"
    );
    let generation = fixture.turn.record(|record| record.active_turn_generation);
    fixture
        .turn
        .state
        .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
    release_tx.send(()).unwrap();
    fixture.wait_for_received_notices();
    *fixture
        .turn
        .state
        .capture_lifetime
        .before_capture
        .lock()
        .unwrap() = None;
    let (line, _) = fixture.line();
    assert!(
        !line.contains(&receipt.verifications[0].record_id),
        "a delivered settlement is not told again: {line}"
    );
}

#[test]
fn a_late_close_worker_does_not_add_a_second_settled_text() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let receipt = fixture.receive(false);
    fixture.finish();
    // The close worker's read came back after its deadline, so its line's
    // reason differs from the line the settlement step presented.
    let registration = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations[&fixture.run_id]
        .clone();
    let late = ReceivedCheckNotice::read(
        &registration,
        std::time::Instant::now() - Duration::from_secs(1),
    )
    .expect("the settled receipt reads");
    assert!(late.line().contains("deadline elapsed"));
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        AppState::publish_received_launcher_notice_locked(&mut inner, &late, false);
    }
    let (line, _) = fixture.line();
    assert_eq!(
        line.matches(receipt.verifications[0].record_id.as_str())
            .count(),
        1,
        "{line}"
    );
}

#[test]
fn a_lint_only_runs_settlement_with_no_launch_row_reaches_the_next_turn() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = RegisteredLauncherTurn::committed_lint();
    let receipt = fixture.receive(false);
    {
        let inner = fixture.turn.state.inner.lock().unwrap();
        assert!(matches!(
            inner.test_run_registrations[&fixture.run_id].verification_record,
            Some(TestRunVerificationAck::Settled { .. })
        ));
        assert!(
            !inner.test_run_observations.values().any(|row| row
                .artifact
                .as_ref()
                .is_some_and(|artifact| artifact.run_id == fixture.run_id)),
            "no launch observation row carries the run"
        );
    }
    fixture.turn.finish();
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled outcome.")
        .prompt;
    assert!(
        prompt
            .matches(receipt.verifications[0].record_id.as_str())
            .count()
            == 1
            && prompt.contains("failed"),
        "{prompt}"
    );
}

#[test]
fn a_settlement_whose_fragment_has_no_room_to_grow_is_still_told() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    // The run's pending fragment sits in a merged credit line already at its
    // size limit, so the settled text cannot replace it in place.
    let run_id = fixture.run_id.clone();
    fixture.turn.record_mut(|record| {
        let pending = record.engram.pending_source_root_line.clone().unwrap();
        assert!(pending.contains(&run_id), "{pending}");
        let full = pending
            .lines()
            .map(|line| {
                if !line.contains(&run_id) {
                    return line.to_owned();
                }
                let room = ENGRAM_CHECK_CREDIT_LINE_MAX_BYTES - line.len() - " Also: ".len();
                format!("{line} Also: {}", "x".repeat(room))
            })
            .collect::<Vec<_>>()
            .join("\n");
        record.engram.pending_source_root_line = Some(full);
    });
    let receipt = fixture.receive(false);
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled outcome.")
        .prompt;
    assert!(
        prompt
            .matches(receipt.verifications[0].record_id.as_str())
            .count()
            == 1
            && prompt.contains("failed"),
        "{prompt}"
    );
}

#[test]
fn an_undelivered_settlement_is_told_once_after_a_host_restart() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let carried = fixture.turn.begin_prompt("Carry on.").prompt;
    assert!(carried.contains(&fixture.run_id), "{carried}");
    let generation = fixture.turn.record(|record| record.active_turn_generation);
    fixture
        .turn
        .state
        .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
    fixture.turn.end();
    let receipt = fixture.receive(false);
    let record_id = receipt.verifications[0].record_id.clone();
    // What a host started from the saved state puts before that session's
    // next prompt.
    let after_restart = || {
        let loaded = load_state(fixture.turn.state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        let index = loaded.find_session_index(&fixture.turn.session_id).unwrap();
        loaded.sessions[index]
            .engram
            .pending_source_root_line
            .clone()
            .unwrap_or_default()
    };
    // The host stops before any prompt carried the settlement.
    let line = after_restart();
    assert_eq!(line.matches(record_id.as_str()).count(), 1, "{line}");
    assert!(line.contains("failed"), "{line}");
    // Once an accepted prompt carried it, a restart does not tell it again.
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled outcome.")
        .prompt;
    assert_eq!(prompt.matches(record_id.as_str()).count(), 1, "{prompt}");
    let generation = fixture.turn.record(|record| record.active_turn_generation);
    fixture
        .turn
        .state
        .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
    let line = after_restart();
    assert!(!line.contains(&record_id), "{line}");
    // A delivery that releases a held run asks compaction to select again.
    // Under one lock, so no rescan pass can select in between.
    let mut inner = fixture.turn.state.inner.lock().unwrap();
    inner
        .test_run_registrations
        .update_unindexed_fields(&fixture.run_id, |row| {
            row.settlement_notice_undelivered = true
        });
    let examined_before = Some(inner.revision);
    inner.test_runs.compaction_examined_revision = examined_before;
    assert!(AppState::note_settlement_notices_delivered_locked(
        &mut inner,
        &fixture.turn.session_id,
        &prompt
    ));
    assert_eq!(
        inner.test_runs.compaction_examined_revision, examined_before,
        "delivering a settlement notice marks the released run without clearing global compaction_examined_revision"
    );
    assert!(
        inner
            .test_runs
            .pending_compaction_runs
            .contains(&fixture.run_id),
        "delivering a settlement notice must queue the released run for scoped compaction"
    );
}

#[test]
fn a_successor_holding_an_inherited_named_root_is_told_its_runs_settlement() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    // After a handoff the root keeps its predecessor as the namer, while the
    // run belongs to the successor holding the same claim. The run's own
    // owner is told even once the root's claim has moved on: the current
    // registration and its settled receipt are the authority, not the root.
    for claim_matches in [true, false] {
        let mut fixture = RegisteredLauncherTurn::committed();
        fixture.background_reply();
        fixture.finish();
        {
            let mut inner = fixture.turn.state.inner.lock().unwrap();
            let root = &mut inner.engram_work_source_roots[0];
            assert_eq!(root.named_by_session, fixture.turn.session_id);
            root.named_by_session = "session-predecessor".to_owned();
            if !claim_matches {
                root.claim_fence += 1;
            }
        }
        let receipt = fixture.receive(false);
        let (line, _) = fixture.line();
        assert_eq!(
            line.matches(receipt.verifications[0].record_id.as_str())
                .count(),
            1,
            "claim_matches={claim_matches}: {line}"
        );
    }
}

#[test]
fn every_settlement_still_undelivered_reaches_the_very_next_prompt_once() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    // Three failed runs of this owner settle before its next turn: this
    // fixture's run and two more registered to the same owner, presented by
    // the same settlement step.
    let first = fixture.receive(false);
    let mut records = vec![first.verifications[0].record_id.clone()];
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let settled = inner.test_run_registrations[&fixture.run_id].clone();
        for ordinal in 1..=2u32 {
            let mut run = settled.clone();
            run.run_id = format!("{}-{ordinal}", fixture.run_id);
            run.settlement_notice_undelivered = false;
            let mut receipt = first.clone();
            receipt.verifications[0].record_id = format!("{ordinal:032x}");
            let Some(TestRunVerificationAck::Settled { body_digest, .. }) =
                settled.verification_record.clone()
            else {
                panic!("the fixture's run settled");
            };
            run.verification_record = Some(TestRunVerificationAck::Settled {
                receipt: receipt.clone(),
                body_digest,
            });
            inner
                .test_run_registrations
                .insert(run.run_id.clone(), run.clone());
            records.push(receipt.verifications[0].record_id.clone());
            let mut notice = ReceivedCheckNotice {
                registration: run,
                receipt,
                deadline: std::time::Instant::now() + phase_sync::BEYOND_DEADLOCK_GUARD,
            };
            AppState::present_settled_receipt_locked(&mut inner, &mut notice);
        }
    }
    // Later check-credit feedback long enough to force the merge cut, and
    // more host lines than the pending-line cap keeps.
    fixture.turn.record_mut(|record| {
        for ordinal in 0..3 {
            record.engram.set_pending_source_root_line(format!(
                "{ENGRAM_CHECK_CREDIT_LINE_PREFIX} later check {ordinal} {}",
                "x".repeat(ENGRAM_CHECK_CREDIT_LINE_MAX_BYTES / 2)
            ));
        }
        for ordinal in 0..6 {
            record
                .engram
                .set_pending_source_root_line(format!("[TermAl] host line {ordinal}"));
        }
    });
    let prompt = fixture
        .turn
        .begin_prompt("Report the settled outcomes.")
        .prompt;
    for record in &records {
        assert_eq!(
            prompt.matches(record.as_str()).count(),
            1,
            "{record}: {prompt}"
        );
    }
    let generation = fixture.turn.record(|record| record.active_turn_generation);
    fixture
        .turn
        .state
        .acknowledge_engram_source_root_line_delivery(&fixture.turn.session_id, generation);
    fixture.turn.end();
    let prompt = fixture.turn.begin_prompt("Carry on.").prompt;
    for record in &records {
        assert!(!prompt.contains(record.as_str()), "{record}: {prompt}");
    }
}

#[test]
fn a_settlement_pending_when_engram_is_turned_off_still_reaches_the_next_prompt() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let receipt = fixture.receive(false);
    let record_id = receipt.verifications[0].record_id.clone();
    assert_eq!(fixture.line().0.matches(record_id.as_str()).count(), 1);
    // Turning Engram off resets the session's association and its pending
    // host lines; the settlement already presented under the claim stays.
    let project_id = fixture
        .turn
        .record(|record| record.session.project_id.clone().unwrap());
    fixture
        .turn
        .state
        .update_project_engram_settings(
            &project_id,
            EngramProjectSettings {
                enabled: false,
                ..EngramProjectSettings::default()
            },
        )
        .expect("disabling Engram should succeed");
    assert!(
        fixture
            .turn
            .record(|record| record.engram.work_binding.is_none()),
        "the association was reset"
    );
    let (line, _) = fixture.line();
    assert_eq!(line.matches(record_id.as_str()).count(), 1, "{line}");
}

#[test]
fn a_receipt_settling_after_engram_is_turned_off_still_reaches_its_owner() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    // The receipt is already held when Engram is turned off: the run's own
    // record is read just before the Settled step, and the project's Engram
    // association ends right then.
    let project_id = fixture
        .turn
        .record(|record| record.session.project_id.clone().unwrap());
    let state = fixture.turn.state.clone();
    TEST_RECEIVED_NOTICE_SOURCE_READ.lock().unwrap().insert(
        fixture.run_id.clone(),
        Box::new(move |_| {
            state
                .update_project_engram_settings(
                    &project_id,
                    EngramProjectSettings {
                        enabled: false,
                        ..EngramProjectSettings::default()
                    },
                )
                .expect("disabling Engram should succeed");
        }),
    );
    let receipt = fixture.receive(false);
    assert!(
        fixture
            .turn
            .record(|record| record.engram.work_binding.is_none()),
        "the association ended before the settlement"
    );
    let (line, _) = fixture.line();
    assert_eq!(
        line.matches(receipt.verifications[0].record_id.as_str())
            .count(),
        1,
        "{line}"
    );
}

#[test]
fn only_the_current_registrations_settled_receipt_is_presented() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let receipt = fixture.receive(false);
    let mut other = receipt.clone();
    other.verifications[0].record_id = "0123456789abcdef0123456789abcdef".to_owned();
    let mut inner = fixture.turn.state.inner.lock().unwrap();
    let current = inner.test_run_registrations[&fixture.run_id].clone();
    let deadline = std::time::Instant::now() + phase_sync::BEYOND_DEADLOCK_GUARD;
    // Not the current registration: another request under the same run id.
    let mut stale = current.clone();
    stale.request_identity = "another-request".to_owned();
    AppState::present_settled_receipt_locked(
        &mut inner,
        &mut ReceivedCheckNotice {
            registration: stale,
            receipt: other.clone(),
            deadline,
        },
    );
    // Not settled: the host holds this receipt as received only.
    let Some(TestRunVerificationAck::Settled { body_digest, .. }) =
        current.verification_record.clone()
    else {
        panic!("the fixture's run settled");
    };
    inner.test_run_registrations.update(&fixture.run_id, |row| {
        row.verification_record = Some(TestRunVerificationAck::Received {
            receipt: other.clone(),
            body_digest,
        })
    });
    let received = inner.test_run_registrations[&fixture.run_id].clone();
    AppState::present_settled_receipt_locked(
        &mut inner,
        &mut ReceivedCheckNotice {
            registration: received,
            receipt: other.clone(),
            deadline,
        },
    );
    let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
    let line = inner.sessions[index]
        .engram
        .pending_source_root_line
        .clone()
        .unwrap_or_default();
    assert!(
        !line.contains(other.verifications[0].record_id.as_str()),
        "{line}"
    );
}

#[test]
fn a_receipt_settling_while_the_runs_results_cannot_be_read_is_still_told() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    // The record was built and answered; its results cannot be read just
    // when the host completes it. The settlement and its notice rest on the
    // validated receipt, not on another read of the run's files.
    let results = fixture.directory.join("results.json");
    let (receipt, settlement) = fixture.receive_until_with(false, None, &|| {
        fs::write(&results, "{").unwrap();
    });
    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled);
    let (line, _) = fixture.line();
    assert_eq!(
        line.matches(receipt.verifications[0].record_id.as_str())
            .count(),
        1,
        "{line}"
    );
}

#[test]
fn a_held_receipt_whose_inputs_cannot_be_read_now_is_retried_and_a_body_not_utf8_refused() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.receive_not_durable();
    let registration = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations[&fixture.run_id]
        .clone();
    let results = fixture.directory.join("results.json");
    let readable = fs::read(&results).unwrap();
    // Unreadable just now: the held receipt waits for a later tick, and no
    // refusal of its body is recorded.
    fs::write(&results, "{").unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::Waiting
    ));
    assert!(matches!(
        engram_verification_record_progress(&fixture.directory),
        Some(EngramVerificationRecordProgress::Received { .. })
    ));
    // Readable again: the same body is the host's, and the receipt settles it.
    fs::write(&results, &readable).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::ReceiptHeld { .. }
    ));
    // The request whose read fails just now (here a directory in its place,
    // which no read takes for a missing file) is retried the same way.
    let request = fixture.directory.join("request.json");
    let request_bytes = fs::read(&request).unwrap();
    fs::remove_file(&request).unwrap();
    fs::create_dir(&request).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::Waiting
    ));
    assert!(matches!(
        engram_verification_record_progress(&fixture.directory),
        Some(EngramVerificationRecordProgress::Received { .. })
    ));
    fs::remove_dir(&request).unwrap();
    fs::write(&request, &request_bytes).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::ReceiptHeld { .. }
    ));
    // So is the frozen body whose read fails just now: not unreadable.
    let body = fixture.directory.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE);
    let body_bytes = fs::read(&body).unwrap();
    fs::remove_file(&body).unwrap();
    fs::create_dir(&body).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::Waiting
    ));
    fs::remove_dir(&body).unwrap();
    fs::write(&body, &body_bytes).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::ReceiptHeld { .. }
    ));
    // A body whose bytes are read but are not UTF-8 does not parse: it is
    // unreadable, a reason left beside the run, not a read to try again.
    fs::write(&body, [0xFF, 0xFE, b'{']).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::Pending(EngramVerificationRecordPending::BodyUnreadable)
    ));
    assert!(matches!(
        engram_verification_record_progress(&fixture.directory),
        Some(EngramVerificationRecordProgress::Pending {
            reason: EngramVerificationRecordPending::BodyUnreadable
        })
    ));
}

#[test]
fn an_unsent_frozen_body_unreadable_now_is_retried_and_one_not_utf8_is_refused() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let state = fixture.turn.state.clone();
    let run_id = fixture.run_id.clone();
    let body = fixture.directory.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE);
    // Frozen but not answered yet: its body cannot be read just now.
    let (_, settlement) = fixture.receive_until_with(false, None, &|| {
        let registration = state.inner.lock().unwrap().test_run_registrations[&run_id].clone();
        assert!(registration.verification_record.is_none());
        let body_bytes = fs::read(&body).unwrap();
        fs::remove_file(&body).unwrap();
        fs::create_dir(&body).unwrap();
        assert!(matches!(
            engram_verification_record_prepare(&registration),
            EngramVerificationRecordPrepared::Waiting
        ));
        fs::remove_dir(&body).unwrap();
        // Read, but not UTF-8: a body that does not parse, so unreadable.
        fs::write(&body, [0xFF, 0xFE, b'{']).unwrap();
        assert!(matches!(
            engram_verification_record_prepare(&registration),
            EngramVerificationRecordPrepared::Pending(
                EngramVerificationRecordPending::BodyUnreadable
            )
        ));
        fs::write(&body, &body_bytes).unwrap();
        assert!(matches!(
            engram_verification_record_prepare(&registration),
            EngramVerificationRecordPrepared::Ready(_)
        ));
    });
    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled);
}

#[test]
fn a_typed_run_receipt_settles_only_on_its_original_execution() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    let state = &fixture.turn.state;
    let competing_id = "competing-launch-execution".to_owned();
    let original = {
        let mut inner = state.inner.lock().unwrap();
        let original_id = inner
            .test_run_observations
            .index()
            .artifact_run(&fixture.run_id)
            .next()
            .unwrap()
            .clone();
        let original = inner.test_run_observations.remove(&original_id).unwrap();
        let mut competing = original.clone();
        competing.execution_id.clone_from(&competing_id);
        competing.summary.run_id.clone_from(&competing_id);
        inner
            .test_run_observations
            .insert(competing_id.clone(), competing);
        inner
            .test_run_registrations
            .update(&fixture.run_id, |registration| {
                registration.causal_binding = Some(TestRunCausalBinding::TypedWake {
                    launch_stamp: Uuid::new_v4(),
                    execution_id: original_id,
                });
                registration.typed_launch_admitted = true;
            });
        original
    };
    let (_, settlement) = fixture.receive_until(true, None);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let registration = {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_run_observations
            .insert(original.execution_id.clone(), original);
        inner.test_run_registrations[&fixture.run_id].clone()
    };
    let EngramVerificationRecordPrepared::ReceiptHeld { frozen, receipt } =
        engram_verification_record_prepare(&registration)
    else {
        panic!("receipt should be held for the original execution");
    };
    assert_eq!(
        state.complete_engram_verification_record(&registration, &frozen.body, &receipt),
        EngramVerificationRecordSettlement::Settled
    );
    assert!(
        state.inner.lock().unwrap().test_run_observations[&competing_id]
            .evidence
            .iter()
            .all(|entry| entry.verification_record_id.is_none())
    );
}

#[test]
fn a_held_receipt_no_launch_row_carries_is_kept_and_found_again_after_a_restart() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    // No launch reply carries the run's locator, so no launch row of the
    // run carries its artifact.
    let fixture = RegisteredLauncherTurn::committed();
    let (_, settlement) = fixture.receive_until(false, None);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let state = &fixture.turn.state;
    let registration = state.inner.lock().unwrap().test_run_registrations[&fixture.run_id].clone();
    let Some(TestRunVerificationAck::Received { body_digest, .. }) =
        registration.verification_record.clone()
    else {
        panic!("the receipt is held, not settled");
    };
    let unassociated = || {
        state
            .inner
            .lock()
            .unwrap()
            .test_run_unassociated_receipts
            .get(&fixture.run_id)
            .cloned()
    };
    assert_eq!(unassociated(), Some(body_digest.clone()));
    // A restarted host holds no process-local state: the producer's next
    // look at the held receipt finds it again.
    state
        .inner
        .lock()
        .unwrap()
        .test_run_unassociated_receipts
        .clear();
    let EngramVerificationRecordPrepared::ReceiptHeld { frozen, receipt } =
        engram_verification_record_prepare(&registration)
    else {
        panic!("the held receipt is looked at again");
    };
    assert_eq!(
        state.complete_engram_verification_record(&registration, &frozen.body, &receipt),
        EngramVerificationRecordSettlement::NoLaunchRow
    );
    assert_eq!(unassociated(), Some(body_digest));
}

#[test]
fn a_pending_reason_whose_state_file_cannot_be_written_is_still_kept() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let state = fixture.turn.state.clone();
    let run_id = fixture.run_id.clone();
    let directory = fixture.directory.clone();
    let (_, settlement) = fixture.receive_until_with(false, None, &|| {
        let registration = state.inner.lock().unwrap().test_run_registrations[&run_id].clone();
        let remembered = || {
            state
                .inner
                .lock()
                .unwrap()
                .test_run_record_pending
                .get(&run_id)
                .cloned()
        };
        let body = directory.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE);
        let body_bytes = fs::read(&body).unwrap();
        fs::remove_file(&body).unwrap();
        let state_file = directory.join(ENGRAM_VERIFICATION_RECORD_STATE_FILE);
        let _ = fs::remove_file(&state_file);
        // A run directory that refuses the host's writes: neither temporary
        // file that the body and the state file are written through can be
        // created (a directory stands in each place).
        let blocked = [
            body.with_extension("json.tmp"),
            state_file.with_extension("json.tmp"),
        ];
        for path in &blocked {
            fs::create_dir(path).unwrap();
        }
        assert!(matches!(
            state.prepare_engram_verification_record(&registration),
            EngramVerificationRecordPrepared::Pending(
                EngramVerificationRecordPending::PersistFailed
            )
        ));
        assert!(
            engram_verification_record_progress(&directory).is_none(),
            "no state file beside the run says why"
        );
        assert_eq!(
            remembered(),
            Some(EngramVerificationRecordLook::Pending(
                EngramVerificationRecordPending::PersistFailed
            ))
        );
        for path in &blocked {
            fs::remove_dir(path).unwrap();
        }
        fs::write(&body, &body_bytes).unwrap();
        let built = || {
            state
                .inner
                .lock()
                .unwrap()
                .test_run_record_bodies_built
                .contains(&run_id)
        };
        state
            .inner
            .lock()
            .unwrap()
            .test_run_record_bodies_built
            .remove(&run_id);
        assert!(matches!(
            state.prepare_engram_verification_record(&registration),
            EngramVerificationRecordPrepared::Ready(_)
        ));
        // The look that froze the body says so with it, and is no longer in
        // flight: a run wait follows a record this process may be sending.
        assert!(built());
        assert!(
            !state
                .inner
                .lock()
                .unwrap()
                .test_run_record_looks_in_flight
                .contains_key(&run_id)
        );
        assert_eq!(
            remembered(),
            Some(EngramVerificationRecordLook::NoBlocker),
            "any other outcome replaces it: the look found no blocker"
        );
    });
    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled);
}

#[test]
fn a_settlement_whose_state_file_cannot_be_written_is_read_from_the_host_and_repaired() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let state = fixture.turn.state.clone();
    let directory = fixture.directory.clone();
    // The state file beside the run cannot be written while the record
    // settles (a directory stands where it is written through).
    let blocked = directory
        .join(ENGRAM_VERIFICATION_RECORD_STATE_FILE)
        .with_extension("json.tmp");
    let (receipt, settlement) = fixture.receive_until_with(false, None, &|| {
        fs::create_dir(&blocked).unwrap();
    });
    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled);
    assert!(
        !matches!(
            engram_verification_record_progress(&directory),
            Some(EngramVerificationRecordProgress::Settled { .. })
        ),
        "the launcher summary's copy did not take the settlement"
    );
    // The exact run read reports the host's own settled record anyway.
    let mut diagnostics = TestRunRegistrationDiagnostics::new(&state.server_instance_id);
    let Ok(response) =
        get_test_run_observed(state.clone(), &fixture.run_id, &mut diagnostics, true)
    else {
        panic!("the exact run read answers");
    };
    let view = response.0.detail.verification_record.clone();
    assert_eq!(
        view,
        Some(TestRunVerificationRecordView {
            state: "settled",
            record_ids: receipt
                .verifications
                .iter()
                .map(|record| record.record_id.clone())
                .collect(),
            run_outcome: Some(receipt.run_outcome),
            detail: None,
        })
    );
    // Only under the request identity its selection recorded: a registration
    // under the same run id for another request lends that detail nothing.
    let selected = diagnostics.request_digest.clone();
    assert!(selected.is_some());
    {
        let inner = state.inner.lock().unwrap();
        assert_eq!(
            test_run_verification_record_for_detail(&inner, &response.0.run, selected.as_deref()),
            view
        );
        assert_eq!(
            test_run_verification_record_for_detail(
                &inner,
                &response.0.run,
                Some("another-request-under-the-same-run-id"),
            ),
            None
        );
    }
    // Writable again: the producer's next tick writes the copy, so the
    // launcher summary converges.
    fs::remove_dir(&blocked).unwrap();
    state.engram_verification_records_tick();
    assert!(matches!(
        engram_verification_record_progress(&directory),
        Some(EngramVerificationRecordProgress::Settled { .. })
    ));
    // The authoritative read answers from the host alone, through the HTTP
    // route, even once the run's own results no longer read.
    fs::write(directory.join("results.json"), "{").unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let app = app_router(state.clone());
    let read = |target: String| {
        runtime.block_on(request_json::<Value>(
            &app,
            Request::builder().uri(target).body(Body::empty()).unwrap(),
        ))
    };
    let (status, body) = read(format!(
        "/api/test-runs/{}?view=verification",
        fixture.run_id
    ));
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["runId"], json!(fixture.run_id));
    assert_eq!(body["verificationRecord"]["state"], "settled", "{body}");
    assert_eq!(
        body["verificationRecord"]["recordIds"],
        json!(
            receipt
                .verifications
                .iter()
                .map(|record| record.record_id.clone())
                .collect::<Vec<_>>()
        )
    );
    let (status, _) = read("/api/test-runs/test-unknown-run?view=verification".to_owned());
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[path = "engram_verification_unassociated.rs"]
mod unassociated;
