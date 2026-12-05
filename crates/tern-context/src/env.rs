//! The small, volatile environment block injected into the first user message.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone};

use crate::repomap::{DEFAULT_MAX_ENTRIES, IndexOptions, index_repo_with};
use crate::util::resolve_dir;

/// Upper bound on every git invocation so a hung repository cannot stall a
/// session.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Tag wrapping the environment block.
pub const ENVIRONMENT_TAG: &str = "environment";

/// Builds the small, volatile environment block injected into the first user
/// message of a session.
///
/// It must not be placed in the system prompt: the date, git branch, and git
/// status change between sessions and would otherwise invalidate the provider's
/// prefix cache.
pub fn build_initial_context<Tz>(work_dir: impl AsRef<Path>, now: DateTime<Tz>) -> String
where
    Tz: TimeZone,
    Tz::Offset: fmt::Display,
{
    let dir =
        resolve_dir(&work_dir).unwrap_or_else(|_| tern_safepath::clean_path(work_dir.as_ref()));

    let mut out = String::new();
    out.push_str(&format!("<{ENVIRONMENT_TAG}>\n"));
    out.push_str(&format!("Working directory: {}\n", dir.display()));
    out.push_str(&format!(
        "Platform: {}/{}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!("Date: {}\n", now.format("%Y-%m-%d")));

    if inside_git_repo(&dir) {
        if let Some(branch) = git_branch(&dir) {
            out.push_str(&format!("Git branch: {branch}\n"));
        }
        match run_git(&dir, &["status", "--short"]) {
            Some(status) if !status.is_empty() => {
                out.push_str("Git status:\n");
                out.push_str(&status);
                out.push('\n');
            }
            _ => out.push_str("Git status: clean\n"),
        }
    }

    // A compact repository map is injected once, with the rest of the volatile
    // environment block, so the system prompt (and its prefix cache) stays
    // untouched.
    //
    // Symbols are extracted here, once, so the model starts with a cheap map of
    // the declarations already present in the repository.
    let options = IndexOptions {
        max_entries: DEFAULT_MAX_ENTRIES,
        include_symbols: true,
        ..IndexOptions::default()
    };
    if let Ok(index) = index_repo_with(&dir, &options) {
        let formatted = index.format();
        if !formatted.is_empty() {
            out.push_str(&formatted);
            out.push('\n');
        }
    }

    out.push_str(&format!("</{ENVIRONMENT_TAG}>"));
    out
}

/// Reports whether `dir` is inside a git work tree.
pub fn inside_git_repo(dir: &Path) -> bool {
    run_git(dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() == Some("true")
}

/// Returns the current branch name, falling back to the symbolic ref for
/// repositories whose HEAD has no commits yet.
pub fn git_branch(dir: &Path) -> Option<String> {
    if let Some(branch) = run_git(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        && branch != "HEAD"
        && !branch.is_empty()
    {
        return Some(branch);
    }
    run_git(dir, &["symbolic-ref", "--short", "HEAD"]).filter(|branch| !branch.is_empty())
}

/// Runs `git -C dir <args>` and returns trimmed stdout, or `None` when git is
/// missing, fails, or exceeds [`GIT_TIMEOUT`].
fn run_git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    // Drain stdout on a separate thread so a large status cannot fill the pipe
    // while we wait for the process to exit.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });

    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let buffer = reader.join().unwrap_or_default();
    let status = status?;
    if !status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&buffer).trim().to_string())
}

/// Resolves the working directory the environment block will report.
pub fn working_directory(work_dir: impl AsRef<Path>) -> PathBuf {
    resolve_dir(&work_dir).unwrap_or_else(|_| tern_safepath::clean_path(work_dir.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{must_index, run_git_test, write_test_file};
    use chrono::TimeZone;
    use tempfile::TempDir;

    #[test]
    fn builds_context_without_git() {
        let dir = TempDir::new().unwrap();
        let now = chrono::Utc
            .with_ymd_and_hms(2025, 3, 4, 15, 16, 17)
            .unwrap();

        let out = build_initial_context(dir.path(), now);
        let absolute = tern_safepath::clean_path(dir.path());

        must_index(&out, "<environment>");
        must_index(&out, &format!("Working directory: {}", absolute.display()));
        must_index(
            &out,
            &format!(
                "Platform: {}/{}",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        );
        must_index(&out, "Date: 2025-03-04");
        must_index(&out, "</environment>");

        if !inside_git_repo(&absolute) {
            assert!(!out.contains("Git branch:"), "{out}");
        }
        assert_eq!(build_initial_context(dir.path(), now), out);
    }

    #[test]
    fn builds_context_with_git() {
        let dir = TempDir::new().unwrap();
        if run_git_test(dir.path(), &["init"]).is_err() {
            return;
        }
        run_git_test(dir.path(), &["config", "user.email", "test@example.com"]).unwrap();
        run_git_test(dir.path(), &["config", "user.name", "Test"]).unwrap();
        run_git_test(dir.path(), &["checkout", "-B", "main"]).unwrap();
        write_test_file(&dir.path().join("untracked.txt"), "hello\n");

        let now = chrono::Utc
            .with_ymd_and_hms(2025, 12, 31, 23, 59, 0)
            .unwrap();
        let out = build_initial_context(dir.path(), now);

        must_index(&out, "Git branch: main");
        must_index(&out, "Git status:\n");
        must_index(&out, "?? untracked.txt");
        must_index(&out, "Date: 2025-12-31");

        // A clean repository reports "clean" instead of an empty status block.
        run_git_test(dir.path(), &["add", "untracked.txt"]).unwrap();
        run_git_test(dir.path(), &["commit", "-m", "initial"]).unwrap();
        let clean = build_initial_context(dir.path(), now);
        must_index(&clean, "Git status: clean");
        assert!(!clean.contains("?? untracked.txt"), "{clean}");
    }

    #[test]
    fn environment_block_includes_source_symbols() {
        let dir = TempDir::new().unwrap();
        write_test_file(
            &dir.path().join("src/lib.rs"),
            "pub fn hello() {}\npub struct Greeting;\n",
        );
        write_test_file(&dir.path().join("README.md"), "# docs\n");

        let now = chrono::Utc.with_ymd_and_hms(2025, 6, 7, 8, 9, 10).unwrap();
        let out = build_initial_context(dir.path(), now);

        must_index(&out, "<repo-map>");
        must_index(&out, "Symbols:");
        must_index(&out, "fn:hello");
        must_index(&out, "struct:Greeting");
        must_index(&out, "src/lib.rs");
        must_index(&out, "</repo-map>");
    }

    #[test]
    fn resolves_branch_for_unborn_head() {
        let dir = TempDir::new().unwrap();
        if run_git_test(dir.path(), &["init"]).is_err() {
            return;
        }
        let _ = run_git_test(dir.path(), &["checkout", "-B", "trunk"]);
        assert_eq!(git_branch(dir.path()).as_deref(), Some("trunk"));
    }

    #[test]
    fn run_git_tolerates_missing_repository() {
        let dir = TempDir::new().unwrap();
        assert!(run_git(dir.path(), &["rev-parse", "--show-toplevel"]).is_none());
        assert!(!inside_git_repo(dir.path()));
    }

    #[test]
    fn working_directory_is_absolute() {
        let dir = TempDir::new().unwrap();
        let resolved = working_directory(dir.path());
        assert!(resolved.is_absolute());
        assert_eq!(resolved, tern_safepath::clean_path(dir.path()));

        let cwd = std::env::current_dir().unwrap();
        assert_eq!(working_directory(""), tern_safepath::clean_path(&cwd));
    }
}
