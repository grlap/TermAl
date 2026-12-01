//! Reuse immutable repository bytes; every case owns all of its writable files.
use super::*;

fn initialize(root: &FsPath) {
    run_git_test_command(root, &["init", "--quiet"]);
    run_git_test_command(root, &["config", "user.email", "termal-tests@example.com"]);
    run_git_test_command(root, &["config", "user.name", "TermAl tests"]);
    fs::write(root.join("README.md"), "checked\n").unwrap();
    run_git_test_command(root, &["add", "README.md"]);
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
