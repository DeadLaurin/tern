//! Git working-tree integration.
//!
//! Ported from Go's `internal/integrations/git.go`. The module parses
//! `git status --porcelain=v2` into a structured snapshot, produces unified
//! diffs (including untracked files), stages/unstages paths, commits, pushes,
//! and drafts commit messages with an optional [`Provider`].
//!
//! All path arguments are separated from options with `--`, and untracked file
//! content is read through [`tern_safepath`] with a hard byte cap.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use tern_provider::{ChatRequest, Message, Provider, StreamEvent};
use tern_safepath::{read_workspace_file_capped, resolve_workspace_path};
use tokio_util::sync::CancellationToken;

use crate::Error;
use crate::command::{CommandError, run_command};

/// Timeout for ordinary git reads and index operations.
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(15);
/// Timeout for `git push`, which may need to contact a remote.
pub const PUSH_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum bytes returned from [`diff`], and maximum bytes read for an
/// untracked file.
pub const MAX_DIFF_BYTES: usize = 64 * 1024;
/// Timeout for drafting a commit message with a model provider.
pub const DRAFT_TIMEOUT: Duration = Duration::from_secs(20);

const MAX_COUNT_BYTES: u64 = 1 << 20;
const MAX_PROMPT_DIFF: usize = 8000;
const MAX_PROMPT_FILES: usize = 25;
const COMMIT_SYSTEM_PROMPT: &str = "Write a single concise conventional commit message (max 72 chars, e.g. 'feat(tui): add git diff sidebar'). Output ONLY the commit message line with no quotes, no markdown, and no explanation.";

/// One modified, staged, or untracked path in a git repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    /// Repository-relative path of the changed file.
    pub path: String,
    /// Source path for a rename or copy.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub orig_path: String,
    /// Porcelain status letter, such as `M`, `A`, `D`, `R`, or `?`.
    pub status: String,
    /// Whether the change is staged in the index.
    pub staged: bool,
    /// Whether the file also has unstaged modifications.
    pub unstaged: bool,
    /// Whether the file is untracked.
    pub untracked: bool,
    /// Added lines reported by `git diff --numstat`.
    pub added: i64,
    /// Removed lines reported by `git diff --numstat`.
    pub removed: i64,
}

/// A point-in-time snapshot of a git working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    /// Whether `work_dir` is inside a git working tree.
    pub is_repo: bool,
    /// Current branch name (or a detached-HEAD marker).
    pub branch: String,
    /// Configured upstream, when any.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upstream: String,
    /// Commits ahead of the upstream.
    pub ahead: i64,
    /// Commits behind the upstream.
    pub behind: i64,
    /// Changed files, staged entries first, then sorted by path.
    pub files: Vec<FileChange>,
    /// Number of files with staged changes.
    pub staged_count: i64,
    /// Sum of added lines across all changes.
    pub total_added: i64,
    /// Sum of removed lines across all changes.
    pub total_removed: i64,
    /// `origin` remote URL, when present.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_url: String,
    /// `owner/repo` extracted from a GitHub remote URL.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo_slug: String,
    /// Error while reading status, if any.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Summary of a git commit (and an optional push).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitResult {
    /// Abbreviated commit SHA.
    pub sha: String,
    /// First line of the commit output.
    pub summary: String,
    /// Whether the commit was pushed.
    pub pushed: bool,
    /// Output of the push, when one happened.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub push_output: String,
}

static GITHUB_SLUG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"github\.com[:/]([^/\s]+/[^/\s]+?)(?:\.git)?$").expect("valid GitHub slug regex")
});

async fn git<S: AsRef<OsStr>>(
    work_dir: &Path,
    args: impl IntoIterator<Item = S>,
    timeout: Duration,
) -> Result<String, CommandError> {
    run_command(work_dir, "git", args, timeout).await
}

/// Inspects the git working tree in `work_dir`.
///
/// Returns [`GitStatus::default`] (with `is_repo == false`) when the directory
/// is not a git working tree. Status failures are reported through
/// [`GitStatus::error`] rather than a `Result`, matching the Go API.
pub async fn status(work_dir: impl AsRef<Path>) -> GitStatus {
    let work_dir = work_dir.as_ref();
    if work_dir.as_os_str().is_empty() || work_dir.to_string_lossy().trim().is_empty() {
        return GitStatus::default();
    }

    match git(
        work_dir,
        ["rev-parse", "--is-inside-work-tree"],
        DEFAULT_GIT_TIMEOUT,
    )
    .await
    {
        Ok(out) if out.trim() == "true" => {}
        _ => return GitStatus::default(),
    }

    let mut snapshot = GitStatus {
        is_repo: true,
        ..GitStatus::default()
    };

    let raw = match git(
        work_dir,
        ["status", "--porcelain=v2", "--branch"],
        DEFAULT_GIT_TIMEOUT,
    )
    .await
    {
        Ok(raw) => raw,
        Err(err) => {
            snapshot.error = err.to_string();
            return snapshot;
        }
    };

    let mut files: HashMap<String, FileChange> = HashMap::new();

    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }

        if let Some(value) = line.strip_prefix("# branch.head ") {
            snapshot.branch = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("# branch.upstream ") {
            snapshot.upstream = value.trim().to_string();
        } else if let Some(value) = line.strip_prefix("# branch.ab ") {
            for part in value.split_whitespace() {
                if let Some(ahead) = part.strip_prefix('+') {
                    snapshot.ahead = ahead.parse().unwrap_or(0);
                } else if let Some(behind) = part.strip_prefix('-') {
                    snapshot.behind = behind.parse().unwrap_or(0);
                }
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") {
            // Ordinary (1) or rename/copy (2) changed entry.
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 9 {
                continue;
            }
            let xy = fields[1];
            let (path, orig_path) = if line.starts_with("2 ") {
                // The path pair after the nine header fields is tab-separated
                // and each side may contain spaces, so do not split on spaces.
                let rest = nth_field_tail(line, 9);
                match rest.split_once('\t') {
                    Some((path, orig)) => (path.to_string(), Some(orig.to_string())),
                    None => (rest.to_string(), None),
                }
            } else {
                (nth_field_tail(line, 8).to_string(), None)
            };
            if path.is_empty() {
                continue;
            }

            let change = ensure_change(&mut files, &path);
            if let Some(orig) = orig_path
                && !orig.is_empty()
            {
                change.orig_path = orig;
            }
            let xy = xy.as_bytes();
            if let Some(&status) = xy.first()
                && status != b'.'
            {
                change.staged = true;
                change.status = (status as char).to_string();
            }
            if let Some(&status) = xy.get(1)
                && status != b'.'
            {
                change.unstaged = true;
                if change.status.is_empty() {
                    change.status = (status as char).to_string();
                }
            }
        } else if line.starts_with("u ") {
            let path = nth_field_tail(line, 10);
            if !path.is_empty() {
                let change = ensure_change(&mut files, path);
                change.unstaged = true;
                change.status = "U".to_string();
            }
        } else if let Some(path) = line.strip_prefix("? ")
            && !path.is_empty()
        {
            let change = ensure_change(&mut files, path);
            change.untracked = true;
            change.status = "?".to_string();
        }
    }

    apply_numstat(work_dir, &["diff", "--numstat"], &mut files).await;
    apply_numstat(work_dir, &["diff", "--cached", "--numstat"], &mut files).await;

    let mut changed = Vec::with_capacity(files.len());
    for change in files.values_mut() {
        if change.untracked && change.added == 0 {
            change.added = count_file_lines(work_dir, &change.path);
        }
        if change.staged {
            snapshot.staged_count += 1;
        }
        snapshot.total_added += change.added;
        snapshot.total_removed += change.removed;
        changed.push(change.clone());
    }
    changed.sort_by(|left, right| {
        right
            .staged
            .cmp(&left.staged)
            .then_with(|| left.path.cmp(&right.path))
    });
    snapshot.files = changed;

    if let Ok(remote) = git(
        work_dir,
        ["remote", "get-url", "origin"],
        DEFAULT_GIT_TIMEOUT,
    )
    .await
    {
        snapshot.remote_url = remote.trim().to_string();
        snapshot.repo_slug = parse_github_slug(&snapshot.remote_url);
    }

    snapshot
}

async fn apply_numstat(work_dir: &Path, args: &[&str], files: &mut HashMap<String, FileChange>) {
    let out = match git(work_dir, args.iter().copied(), DEFAULT_GIT_TIMEOUT).await {
        Ok(out) if !out.is_empty() => out,
        _ => return,
    };

    for line in out.split('\n') {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let added: i64 = parts[0].parse().unwrap_or(0);
        let removed: i64 = parts[1].parse().unwrap_or(0);
        if let Some(change) = files.get_mut(parts[2]) {
            change.added += added;
            change.removed += removed;
        }
    }
}

fn ensure_change<'a>(files: &'a mut HashMap<String, FileChange>, path: &str) -> &'a mut FileChange {
    files.entry(path.to_string()).or_insert_with(|| FileChange {
        path: path.to_string(),
        ..FileChange::default()
    })
}

/// Returns the remainder of `line` after skipping `skip` space-separated
/// fields. The returned slice preserves spaces and tabs inside the tail.
fn nth_field_tail(line: &str, skip: usize) -> &str {
    let bytes = line.as_bytes();
    let mut index = 0;
    let len = bytes.len();

    for _ in 0..skip {
        while index < len && bytes[index] == b' ' {
            index += 1;
        }
        while index < len && bytes[index] != b' ' {
            index += 1;
        }
    }
    while index < len && bytes[index] == b' ' {
        index += 1;
    }
    if index >= len { "" } else { &line[index..] }
}

fn count_file_lines(work_dir: &Path, rel_path: &str) -> i64 {
    // Untracked paths come from the repository: never follow symlinks out of
    // the workspace, never block on a FIFO, and never read unbounded data.
    let Ok((data, _)) = read_workspace_file_capped(work_dir, rel_path, MAX_COUNT_BYTES, true, true)
    else {
        return 0;
    };
    if data.is_empty() || data.contains(&0) {
        return 0;
    }
    let mut lines = data.iter().filter(|&&byte| byte == b'\n').count() as i64;
    if data.last() != Some(&b'\n') {
        lines += 1;
    }
    lines
}

/// Extracts `owner/repo` from an SSH or HTTPS GitHub remote URL.
pub fn parse_github_slug(remote_url: &str) -> String {
    let remote_url = remote_url.trim();
    GITHUB_SLUG_RE
        .captures(remote_url)
        .and_then(|captures| captures.get(1))
        .map(|capture| capture.as_str().to_string())
        .unwrap_or_default()
}

/// Returns the unified diff for one path, or the entire repository when `path`
/// is `None` or empty.
///
/// Untracked files are rendered as a synthetic diff. Paths are resolved through
/// [`tern_safepath`] before git is consulted, so `../x` and escaping symlinks
/// are rejected even when the file is untracked.
pub async fn diff(
    work_dir: impl AsRef<Path>,
    path: Option<&str>,
    staged: bool,
) -> Result<String, Error> {
    let work_dir = work_dir.as_ref();
    if work_dir.as_os_str().is_empty() || work_dir.to_string_lossy().trim().is_empty() {
        return Err(Error::EmptyWorkDir);
    }

    let path = path.unwrap_or("").trim().to_string();
    if !path.is_empty() {
        // Never let a requested path escape the workspace, even before git is
        // consulted: it could be `../x` or a symlink pointing outside.
        resolve_workspace_path(work_dir, &path)?;

        let porcelain = git(
            work_dir,
            ["status", "--porcelain", "--", path.as_str()],
            DEFAULT_GIT_TIMEOUT,
        )
        .await
        .unwrap_or_default();

        if porcelain.starts_with("?? ") && !staged {
            // Only read regular files inside the workspace: reject symlinks and
            // non-regular files, and cap the read to avoid OOM.
            let (data, _) =
                read_workspace_file_capped(work_dir, &path, MAX_DIFF_BYTES as u64, true, true)?;

            if data.contains(&0) {
                return Ok(format!(
                    "diff --git a/{path} b/{path}\nnew file (binary, {} bytes)",
                    data.len()
                ));
            }
            return Ok(render_untracked_diff(&path, &data));
        }
    }

    let mut args: Vec<&str> = vec!["diff"];
    if staged {
        args.push("--cached");
    }
    if !path.is_empty() {
        args.push("--");
        args.push(path.as_str());
    }

    let mut output = git(work_dir, args, DEFAULT_GIT_TIMEOUT).await?;

    // If the unstaged diff for a specific file is empty, fall back to the
    // staged diff so callers still see a file that was just staged.
    if output.is_empty() && !path.is_empty() && !staged {
        output = git(
            work_dir,
            ["diff", "--cached", "--", path.as_str()],
            DEFAULT_GIT_TIMEOUT,
        )
        .await
        .unwrap_or_default();
    }

    if output.len() > MAX_DIFF_BYTES {
        truncate_utf8(&mut output, MAX_DIFF_BYTES);
        output.push_str("\n[... diff truncated ...]");
    }
    Ok(output)
}

fn render_untracked_diff(path: &str, data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let trimmed = text.trim_end_matches('\n');
    let lines: Vec<&str> = trimmed.split('\n').collect();

    let mut output = String::new();
    let _ = write!(
        output,
        "diff --git a/{path} b/{path}\nnew file\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
        lines.len()
    );
    for line in lines {
        output.push('+');
        output.push_str(line);
        output.push('\n');
        if output.len() > MAX_DIFF_BYTES {
            output.push_str("\n[... diff truncated ...]\n");
            break;
        }
    }
    output
}

fn truncate_utf8(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

/// Stages the specified paths, or every change when `paths` is empty.
///
/// Paths are placed after `--` so a leading `-` can never be parsed as a git
/// option.
pub async fn stage<P: AsRef<OsStr>>(work_dir: impl AsRef<Path>, paths: &[P]) -> Result<(), Error> {
    let work_dir = work_dir.as_ref();
    let mut args: Vec<OsString> = vec!["add".into()];
    if paths.is_empty() {
        args.push("-A".into());
    } else {
        args.push("--".into());
        args.extend(paths.iter().map(|path| path.as_ref().to_os_string()));
    }
    git(work_dir, args, DEFAULT_GIT_TIMEOUT).await?;
    Ok(())
}

/// Removes the specified paths (or all staged files) from the git index.
///
/// On a repository with an unborn branch `git reset HEAD` fails, so this falls
/// back to `git rm --cached`, mirroring the Go implementation.
pub async fn unstage<P: AsRef<OsStr>>(
    work_dir: impl AsRef<Path>,
    paths: &[P],
) -> Result<(), Error> {
    let work_dir = work_dir.as_ref();
    let mut args: Vec<OsString> = vec!["reset".into(), "HEAD".into()];
    if !paths.is_empty() {
        args.push("--".into());
        args.extend(paths.iter().map(|path| path.as_ref().to_os_string()));
    }

    let reset_error = match git(work_dir, args, DEFAULT_GIT_TIMEOUT).await {
        Ok(_) => return Ok(()),
        Err(err) => err,
    };

    if git(
        work_dir,
        ["rev-parse", "--verify", "--quiet", "HEAD"],
        DEFAULT_GIT_TIMEOUT,
    )
    .await
    .is_err()
    {
        let mut remove: Vec<OsString> = vec!["rm".into(), "--cached".into()];
        if paths.is_empty() {
            remove.push("-r".into());
            remove.push("--".into());
            remove.push(".".into());
        } else {
            remove.push("--".into());
            remove.extend(paths.iter().map(|path| path.as_ref().to_os_string()));
        }
        if git(work_dir, remove, DEFAULT_GIT_TIMEOUT).await.is_ok() {
            return Ok(());
        }
    }

    // Report the more actionable original reset failure.
    Err(Error::Command(reset_error))
}

/// Creates a git commit with `message`.
///
/// When `stage_all` is true, every change is staged first.
pub async fn commit(
    work_dir: impl AsRef<Path>,
    message: &str,
    stage_all: bool,
) -> Result<CommitResult, Error> {
    let work_dir = work_dir.as_ref();
    let message = message.trim();
    if message.is_empty() {
        return Err(Error::CommitMessageRequired);
    }

    if stage_all {
        stage(work_dir, &[] as &[&str]).await?;
    }

    let output = git(work_dir, ["commit", "-m", message], DEFAULT_GIT_TIMEOUT).await?;

    let sha = git(
        work_dir,
        ["rev-parse", "--short", "HEAD"],
        DEFAULT_GIT_TIMEOUT,
    )
    .await
    .unwrap_or_default()
    .trim()
    .to_string();
    let summary = output.split('\n').next().unwrap_or("").trim().to_string();

    Ok(CommitResult {
        sha,
        summary,
        pushed: false,
        push_output: String::new(),
    })
}

/// Pushes the current branch to its upstream, setting `origin` as upstream when
/// none is configured.
pub async fn push(work_dir: impl AsRef<Path>) -> Result<String, Error> {
    let work_dir = work_dir.as_ref();

    match git(work_dir, ["push"], PUSH_TIMEOUT).await {
        Ok(output) => Ok(if output.is_empty() {
            "Pushed successfully".to_string()
        } else {
            output
        }),
        Err(first_error) => {
            let message = first_error.to_string();
            if message.contains("no upstream branch") || message.contains("has no upstream") {
                let branch = git(
                    work_dir,
                    ["rev-parse", "--abbrev-ref", "HEAD"],
                    DEFAULT_GIT_TIMEOUT,
                )
                .await
                .unwrap_or_default()
                .trim()
                .to_string();

                if valid_push_branch(&branch) {
                    // Pass the fully qualified ref after `--` so a branch name
                    // can never be interpreted as an option by git push.
                    let reference = format!("refs/heads/{branch}");
                    match git(
                        work_dir,
                        ["push", "-u", "origin", "--", reference.as_str()],
                        PUSH_TIMEOUT,
                    )
                    .await
                    {
                        Ok(output) => {
                            return Ok(if output.is_empty() {
                                format!("Pushed and set upstream origin/{branch}")
                            } else {
                                output
                            });
                        }
                        Err(err) => return Err(Error::Command(err)),
                    }
                }
            }
            Err(Error::Command(first_error))
        }
    }
}

/// Rejects branch names that could be confused with git options or that contain
/// unsafe whitespace/control characters.
pub fn valid_push_branch(branch: &str) -> bool {
    if branch.is_empty() || branch == "HEAD" || branch.starts_with('-') {
        return false;
    }
    !branch
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
}

/// Commits changes and pushes them in one call.
pub async fn commit_and_push(
    work_dir: impl AsRef<Path>,
    message: &str,
    stage_all: bool,
) -> Result<CommitResult, Error> {
    let work_dir = work_dir.as_ref();
    let mut result = commit(work_dir, message, stage_all).await?;
    let push_output = push(work_dir).await.map_err(|err| {
        Error::Message(format!("committed {}, but push failed: {err}", result.sha))
    })?;
    result.pushed = true;
    result.push_output = push_output;
    Ok(result)
}

/// Generates a concise, single-line commit message from the current diff using
/// the active provider.
///
/// Falls back to a deterministic `chore:` message when no provider/model is
/// available, the request fails, or the model returns nothing usable.
pub async fn draft_commit_message(
    work_dir: impl AsRef<Path>,
    provider: Option<&dyn Provider>,
    model: &str,
) -> Result<String, Error> {
    let work_dir = work_dir.as_ref();
    let snapshot = status(work_dir).await;
    if !snapshot.is_repo {
        return Err(Error::NotGitRepository);
    }
    if snapshot.files.is_empty() {
        return Err(Error::NoChanges);
    }

    let mut diff_text = diff(work_dir, None, snapshot.staged_count > 0)
        .await
        .unwrap_or_default();
    if diff_text.is_empty() {
        diff_text = diff(work_dir, None, false).await.unwrap_or_default();
    }
    if diff_text.len() > MAX_PROMPT_DIFF {
        truncate_utf8(&mut diff_text, MAX_PROMPT_DIFF);
        diff_text.push_str("\n[... truncated ...]");
    }

    let mut file_summary = String::new();
    for (index, change) in snapshot.files.iter().enumerate() {
        if index >= MAX_PROMPT_FILES {
            let _ = writeln!(
                file_summary,
                "... and {} more files",
                snapshot.files.len() - index
            );
            break;
        }
        let _ = writeln!(
            file_summary,
            "{} {} (+{} -{})",
            change.status, change.path, change.added, change.removed
        );
    }

    let Some(provider) = provider else {
        return Ok(fallback_commit_message(&snapshot));
    };
    if model.trim().is_empty() {
        return Ok(fallback_commit_message(&snapshot));
    }

    let request = ChatRequest {
        model: model.to_string(),
        messages: vec![
            Message::system(COMMIT_SYSTEM_PROMPT),
            Message::user(format!(
                "Changed files:\n{file_summary}\nDiff:\n{diff_text}"
            )),
        ],
        max_tokens: 128,
        reasoning_effort: "none".to_string(),
        stream: true,
        ..ChatRequest::default()
    };

    let generate = async {
        let cancel = CancellationToken::new();
        let mut stream = provider.stream(request, cancel).await.ok()?;
        let mut text = String::new();
        while let Some(event) = stream.recv().await {
            if let StreamEvent::TextDelta(delta) = event {
                text.push_str(&delta);
            }
        }
        Some(text)
    };

    let Ok(Some(raw)) = tokio::time::timeout(DRAFT_TIMEOUT, generate).await else {
        return Ok(fallback_commit_message(&snapshot));
    };

    let message = clean_commit_message(&raw);
    if message.is_empty() {
        Ok(fallback_commit_message(&snapshot))
    } else {
        Ok(message)
    }
}

/// Strips markdown/quotes, keeps only the first line, and trims the result.
pub fn clean_commit_message(raw: &str) -> String {
    let mut message = raw
        .trim()
        .trim_matches(|character| matches!(character, '`' | '"' | '\''));
    if let Some(newline) = message.find('\n') {
        message = message[..newline].trim();
    }
    message
        .trim_matches(|character| matches!(character, '`' | '"' | '\''))
        .trim()
        .to_string()
}

/// A deterministic fallback commit message derived from the changed files.
pub fn fallback_commit_message(status: &GitStatus) -> String {
    if status.files.len() == 1 {
        let base = Path::new(&status.files[0].path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string());
        format!("chore: update {base}")
    } else {
        format!("chore: update {} files", status.files.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::TempDir;
    use tern_provider::MockProvider;

    use crate::test_support::init_test_repo;

    fn write(work_dir: &Path, name: &str, data: &str) {
        fs::write(work_dir.join(name), data).unwrap();
    }

    #[tokio::test]
    async fn status_diff_stage_commit_push() {
        let (repo, _bare) = init_test_repo().await;
        let repo = repo.path();

        let snapshot = status(repo).await;
        assert!(snapshot.is_repo);
        assert_eq!(snapshot.branch, "main");
        assert!(snapshot.files.is_empty());

        write(repo, "README.md", "# hello\nworld\n");
        write(repo, "new.txt", "line1\nline2\n");

        let snapshot = status(repo).await;
        assert_eq!(snapshot.files.len(), 2, "{:?}", snapshot.files);
        assert!(snapshot.total_added >= 3);

        let tracked = diff(repo, Some("README.md"), false).await.unwrap();
        assert!(tracked.contains("+world"), "{tracked}");
        let untracked = diff(repo, Some("new.txt"), false).await.unwrap();
        assert!(untracked.contains("+line1"), "{untracked}");

        stage(repo, &["README.md"]).await.unwrap();
        assert_eq!(status(repo).await.staged_count, 1);
        unstage(repo, &["README.md"]).await.unwrap();
        assert_eq!(status(repo).await.staged_count, 0);

        let result = commit_and_push(repo, "feat: add new.txt and update readme", true)
            .await
            .unwrap();
        assert!(!result.sha.is_empty());
        assert!(result.pushed);

        let snapshot = status(repo).await;
        assert!(snapshot.files.is_empty(), "{:?}", snapshot.files);
        assert_eq!(snapshot.ahead, 0);
    }

    #[tokio::test]
    async fn drafts_commit_message_with_provider() {
        let (repo, _bare) = init_test_repo().await;
        write(repo.path(), "README.md", "# updated\n");

        let mock = MockProvider::new();
        mock.queue_script([
            StreamEvent::TextDelta("`docs: update readme title`\n".to_string()),
            StreamEvent::Done {
                finish_reason: Some("stop".to_string()),
            },
        ]);

        let message = draft_commit_message(repo.path(), Some(&mock), "deepseek-flash")
            .await
            .unwrap();
        assert_eq!(message, "docs: update readme title");
    }

    #[test]
    fn parses_github_slugs() {
        let cases = [
            ("git@github.com:DeadLaurin/tern.git", "DeadLaurin/tern"),
            ("https://github.com/DeadLaurin/tern.git", "DeadLaurin/tern"),
            ("https://github.com/DeadLaurin/tern", "DeadLaurin/tern"),
            ("https://gitlab.com/someone/other.git", ""),
            ("", ""),
        ];
        for (input, want) in cases {
            assert_eq!(parse_github_slug(input), want, "input {input:?}");
        }
    }

    #[test]
    fn validates_push_branches() {
        for branch in ["main", "feature/x", "fix-1", "a_b"] {
            assert!(valid_push_branch(branch), "expected valid: {branch:?}");
        }
        for branch in [
            "",
            "HEAD",
            "-x",
            "--upload-pack=evil",
            "a b",
            "a\tb",
            "a\nb",
        ] {
            assert!(!valid_push_branch(branch), "expected invalid: {branch:?}");
        }
    }

    #[test]
    fn cleans_commit_messages() {
        assert_eq!(
            clean_commit_message("`docs: update readme title`\n"),
            "docs: update readme title"
        );
        assert_eq!(clean_commit_message("  \"fix: x\"  \nsecond"), "fix: x");
        assert_eq!(clean_commit_message("\n\n"), "");
    }

    #[tokio::test]
    async fn diff_rejects_symlink_and_traversal() {
        let (repo, _bare) = init_test_repo().await;
        let outside = TempDir::new().unwrap();
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "TOP-SECRET\n").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, repo.path().join("leak.txt")).unwrap();
            assert!(diff(repo.path(), Some("leak.txt"), false).await.is_err());
        }

        let sub = repo.path().join("sub");
        fs::create_dir(&sub).unwrap();
        assert!(
            diff(&sub, Some("../secret.txt"), false).await.is_err(),
            "Diff accepted ../ traversal outside the workspace"
        );
    }

    #[tokio::test]
    async fn diff_caps_untracked_file_reads() {
        let (repo, _bare) = init_test_repo().await;

        let mut big = String::from("head\n");
        while big.len() < 200 * 1024 {
            big.push_str(&"x".repeat(1024));
            big.push('\n');
        }
        big.push_str("TAIL-MARKER\n");
        write(repo.path(), "big.txt", &big);

        let diff = diff(repo.path(), Some("big.txt"), false).await.unwrap();
        assert!(diff.contains("diff truncated"), "expected truncation");
        assert!(!diff.contains("TAIL-MARKER"), "read beyond the cap");
        assert!(diff.len() <= MAX_DIFF_BYTES + 256, "len {}", diff.len());
    }

    #[tokio::test]
    async fn status_handles_renames_with_spaces() {
        let (repo, _bare) = init_test_repo().await;
        let repo = repo.path();

        let old_name = "old name.txt";
        let new_name = "new name.txt";
        write(repo, old_name, "rename me\n");
        run_command(repo, "git", ["add", "--", old_name], DEFAULT_GIT_TIMEOUT)
            .await
            .unwrap();
        run_command(
            repo,
            "git",
            ["commit", "-m", "add old name"],
            DEFAULT_GIT_TIMEOUT,
        )
        .await
        .unwrap();
        run_command(
            repo,
            "git",
            ["mv", "--", old_name, new_name],
            DEFAULT_GIT_TIMEOUT,
        )
        .await
        .unwrap();

        let snapshot = status(repo).await;
        assert_eq!(snapshot.files.len(), 1, "{:?}", snapshot.files);
        let change = &snapshot.files[0];
        assert_eq!(change.path, new_name);
        assert_eq!(change.orig_path, old_name);
        assert_eq!(change.status, "R");
        assert!(change.staged);
    }

    #[tokio::test]
    async fn unstage_works_on_unborn_branch() {
        let repo = TempDir::new().unwrap();
        run_command(
            repo.path(),
            "git",
            ["init", "-b", "main"],
            DEFAULT_GIT_TIMEOUT,
        )
        .await
        .unwrap();
        write(repo.path(), "first.txt", "hello\n");

        stage(repo.path(), &["first.txt"]).await.unwrap();
        assert_eq!(status(repo.path()).await.staged_count, 1);

        // No HEAD exists yet: reset HEAD must fall back to rm --cached.
        unstage(repo.path(), &["first.txt"]).await.unwrap();
        let snapshot = status(repo.path()).await;
        assert_eq!(snapshot.staged_count, 0);
        assert_eq!(snapshot.files.len(), 1);
        assert!(snapshot.files[0].untracked);
    }
}
