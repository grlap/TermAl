//! Reuse immutable repository bytes; every case owns all of its writable files.
use super::*;

fn initialize(root: &FsPath) {
    run_git_test_command(root, &["init", "--quiet"]);
    run_git_test_command(root, &["config", "user.email", "termal-tests@example.com"]);
    run_git_test_command(root, &["config", "user.name", "TermAl tests"]);
    // Every copy inherits this config. A fixture commit must not start a
    // detached maintenance process that outlives the Git command.
    run_git_test_command(root, &["config", "maintenance.auto", "false"]);
    run_git_test_command(root, &["config", "gc.auto", "0"]);
    fs::write(root.join("README.md"), "checked\n").unwrap();
    // Sibling worktrees live under `.worktrees/`. Ignoring them here saves each
    // case that adds one its own commit.
    fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
    run_git_test_command(root, &["add", "README.md", ".gitignore"]);
    run_git_test_command(root, &["commit", "--quiet", "-m", "checked"]);
}

pub(super) fn prepare_eo_repository(root: &FsPath) {
    static SEED: std::sync::OnceLock<GitRepoSeed> = std::sync::OnceLock::new();
    let seed = SEED.get_or_init(|| {
        GitRepoSeed::capture(
            "eo-repository-seed",
            initialize,
            &[
                "README.md",
                ".gitignore",
                ".git/HEAD",
                ".git/config",
                ".git/index",
                ".git/objects",
                ".git/refs",
            ],
        )
    });
    seed.materialize(root);
}
