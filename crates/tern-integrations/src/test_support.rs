//! Shared setup for integration tests that need a real git repository.

use std::fs;
use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;

use crate::command::run_command;

const TEST_GIT_TIMEOUT: Duration = Duration::from_secs(15);

async fn git(work_dir: &Path, args: &[&str]) {
    run_command(work_dir, "git", args, TEST_GIT_TIMEOUT)
        .await
        .unwrap_or_else(|err| panic!("git {args:?}: {err}"));
}

/// Creates a bare origin plus a clone-like working repository with an initial
/// commit already pushed to `origin/main`.
///
/// Both [`TempDir`] values must be kept alive for the duration of the test.
pub(crate) async fn init_test_repo() -> (TempDir, TempDir) {
    let bare = TempDir::new().expect("bare temp dir");
    git(bare.path(), &["init", "--bare"]).await;

    let repo = TempDir::new().expect("repo temp dir");
    git(repo.path(), &["init", "-b", "main"]).await;
    git(repo.path(), &["config", "user.email", "test@tern.local"]).await;
    git(repo.path(), &["config", "user.name", "Tern Test"]).await;

    let origin = bare.path().to_str().expect("utf-8 temporary path");
    git(repo.path(), &["remote", "add", "origin", origin]).await;

    fs::write(repo.path().join("README.md"), "# hello\n").expect("write README");
    git(repo.path(), &["add", "README.md"]).await;
    git(repo.path(), &["commit", "-m", "initial"]).await;
    git(repo.path(), &["push", "-u", "origin", "main"]).await;

    (repo, bare)
}
