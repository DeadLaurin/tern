//! GitHub CLI integration.
//!
//! Ported from Go's `internal/integrations/github.go`. All actions go through
//! the `gh` binary resolved on `PATH`; user-controlled values are passed as
//! separate argv tokens, validated for option-like refs, and rejected if they
//! contain NUL bytes.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::command::{CommandError, find_on_path, run_command};

/// Timeout for read-only `gh` queries.
pub const GH_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for `gh pr create`, which may contact the network.
pub const GH_CREATE_PR_TIMEOUT: Duration = Duration::from_secs(30);

/// Summary of a GitHub pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    /// Pull-request number.
    pub number: i64,
    /// Pull-request title.
    pub title: String,
    /// State such as `OPEN`, `CLOSED`, or `MERGED`.
    pub state: String,
    /// Browser URL.
    pub url: String,
    /// Whether the pull request is a draft.
    pub draft: bool,
    /// Source branch name.
    #[serde(rename = "head_ref", default, skip_serializing_if = "String::is_empty")]
    pub head_ref_name: String,
    /// Aggregated checks state: `passing`, `failing`, `pending`, or `none`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub checks_state: String,
    /// Review decision such as `APPROVED` or `CHANGES_REQUESTED`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub review_decision: String,
}

/// Summary of a GitHub Actions workflow run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowRunInfo {
    /// Workflow name.
    pub name: String,
    /// Run status such as `completed` or `in_progress`.
    pub status: String,
    /// Run conclusion such as `success` or `failure`.
    pub conclusion: String,
    /// Browser URL.
    pub url: String,
    /// Head branch.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
}

/// Summary of a GitHub issue.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueInfo {
    /// Issue number.
    pub number: i64,
    /// Issue title.
    pub title: String,
    /// Issue state.
    pub state: String,
    /// Browser URL.
    pub url: String,
    /// Label names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

/// Summary of a GitHub release.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// Tag name.
    pub tag_name: String,
    /// Release name.
    pub name: String,
    /// Publication timestamp.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub published_at: String,
    /// Whether this is the latest release.
    pub is_latest: bool,
    /// Browser URL, when known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

/// GitHub integration state for the current repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubStatus {
    /// Whether `gh` is installed and a repository slug is known.
    pub available: bool,
    /// Whether the `gh` CLI was found on `PATH`.
    pub gh_installed: bool,
    /// `owner/repo`, when detected.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    /// Pull request for the current branch, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PullRequestInfo>,
    /// Latest workflow run, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run: Option<WorkflowRunInfo>,
    /// Error while inspecting status, if any.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePullRequest {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    review_decision: String,
    #[serde(default)]
    status_check_rollup: Vec<WireCheck>,
}

#[derive(Debug, Default, Deserialize)]
struct WireCheck {
    #[serde(default)]
    state: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireRun {
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    head_branch: String,
}

#[derive(Debug, Default, Deserialize)]
struct WireIssue {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    labels: Vec<WireLabel>,
}

#[derive(Debug, Default, Deserialize)]
struct WireLabel {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    is_latest: bool,
}

fn ensure_no_nul(value: &str, what: &str) -> Result<(), Error> {
    if value.contains('\0') {
        return Err(Error::InvalidArgument {
            message: format!("{what} contains a NUL byte"),
        });
    }
    Ok(())
}

fn valid_ref(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

fn check_rollup_state(rollup: &[WireCheck]) -> String {
    if rollup.is_empty() {
        return "none".to_string();
    }

    let mut state = "passing";
    for check in rollup {
        let conclusion = check.conclusion.to_uppercase();
        let check_state = check.state.to_uppercase();
        let status = check.status.to_uppercase();

        if matches!(conclusion.as_str(), "FAILURE" | "TIMED_OUT" | "CANCELLED")
            || matches!(check_state.as_str(), "FAILURE" | "ERROR")
        {
            return "failing".to_string();
        }
        if matches!(status.as_str(), "IN_PROGRESS" | "QUEUED")
            || check_state == "PENDING"
            || (conclusion.is_empty() && check_state.is_empty())
        {
            state = "pending";
        }
    }
    state.to_string()
}

async fn gh<S: AsRef<OsStr>>(
    program: &Path,
    work_dir: &Path,
    args: impl IntoIterator<Item = S>,
    timeout: Duration,
) -> Result<String, CommandError> {
    run_command(work_dir, program, args, timeout).await
}

/// Inspects GitHub pull-request and Actions status for `work_dir`.
///
/// Missing `gh`/repository information is reported through the returned
/// [`GitHubStatus`] rather than an error, matching the Go API.
pub async fn get_github_status(work_dir: impl AsRef<Path>, repo_slug: &str) -> GitHubStatus {
    let work_dir = work_dir.as_ref();
    let mut status = GitHubStatus {
        repo: repo_slug.to_string(),
        ..GitHubStatus::default()
    };

    let Some(gh_bin) = find_on_path("gh") else {
        return status;
    };
    status.gh_installed = true;
    if repo_slug.is_empty() {
        return status;
    }
    status.available = true;

    // Pull request for the current branch, if any.
    if let Ok(raw) = gh(
        &gh_bin,
        work_dir,
        [
            "pr",
            "view",
            "--json",
            "number,title,state,url,isDraft,headRefName,reviewDecision,statusCheckRollup",
        ],
        GH_TIMEOUT,
    )
    .await
        && !raw.trim().is_empty()
        && let Ok(wire) = serde_json::from_str::<WirePullRequest>(&raw)
        && wire.number > 0
    {
        status.pr = Some(PullRequestInfo {
            number: wire.number,
            title: wire.title,
            state: wire.state,
            url: wire.url,
            draft: wire.is_draft,
            head_ref_name: wire.head_ref_name,
            checks_state: check_rollup_state(&wire.status_check_rollup),
            review_decision: wire.review_decision,
        });
    }

    // Latest workflow run.
    if let Ok(raw) = gh(
        &gh_bin,
        work_dir,
        [
            "run",
            "list",
            "--limit",
            "1",
            "--json",
            "name,status,conclusion,url,headBranch",
        ],
        GH_TIMEOUT,
    )
    .await
        && !raw.trim().is_empty()
        && let Ok(runs) = serde_json::from_str::<Vec<WireRun>>(&raw)
        && let Some(run) = runs.into_iter().next()
    {
        status.latest_run = Some(WorkflowRunInfo {
            name: run.name,
            status: run.status,
            conclusion: run.conclusion,
            url: run.url,
            branch: run.head_branch,
        });
    }

    status
}

/// Creates a GitHub pull request for the current branch using `gh`.
pub async fn create_pr(
    work_dir: impl AsRef<Path>,
    title: &str,
    body: &str,
    base: &str,
    draft: bool,
) -> Result<String, Error> {
    let work_dir = work_dir.as_ref();
    let Some(gh_bin) = find_on_path("gh") else {
        return Err(Error::GhNotFoundInstall);
    };

    let title = title.trim();
    if title.is_empty() {
        return Err(Error::PrTitleRequired);
    }
    ensure_no_nul(title, "PR title")?;

    let body = body.trim();
    ensure_no_nul(body, "PR body")?;

    let base = base.trim();
    if !base.is_empty() {
        ensure_no_nul(base, "PR base")?;
        if !valid_ref(base) {
            return Err(Error::InvalidRef {
                value: base.to_string(),
            });
        }
    }

    let mut args: Vec<String> = vec![
        "pr".to_string(),
        "create".to_string(),
        "--title".to_string(),
        title.to_string(),
        "--body".to_string(),
        body.to_string(),
    ];
    if !base.is_empty() {
        args.push("--base".to_string());
        args.push(base.to_string());
    }
    if draft {
        args.push("--draft".to_string());
    }

    let output = gh(&gh_bin, work_dir, args, GH_CREATE_PR_TIMEOUT).await?;
    Ok(output.trim().to_string())
}

/// Lists open GitHub pull requests in the repository.
pub async fn list_prs(
    work_dir: impl AsRef<Path>,
    limit: usize,
) -> Result<Vec<PullRequestInfo>, Error> {
    let work_dir = work_dir.as_ref();
    let Some(gh_bin) = find_on_path("gh") else {
        return Err(Error::GhNotFound);
    };

    let limit = if limit == 0 { 10 } else { limit }.to_string();
    let raw = gh(
        &gh_bin,
        work_dir,
        [
            "pr",
            "list",
            "--limit",
            limit.as_str(),
            "--json",
            "number,title,state,url,isDraft,headRefName",
        ],
        GH_TIMEOUT,
    )
    .await?;

    let wire: Vec<WirePullRequest> = serde_json::from_str(&raw)?;
    Ok(wire
        .into_iter()
        .map(|item| PullRequestInfo {
            number: item.number,
            title: item.title,
            state: item.state,
            url: item.url,
            draft: item.is_draft,
            head_ref_name: item.head_ref_name,
            checks_state: String::new(),
            review_decision: item.review_decision,
        })
        .collect())
}

/// Lists open GitHub issues in the repository.
pub async fn list_issues(
    work_dir: impl AsRef<Path>,
    limit: usize,
) -> Result<Vec<IssueInfo>, Error> {
    let work_dir = work_dir.as_ref();
    let Some(gh_bin) = find_on_path("gh") else {
        return Err(Error::GhNotFound);
    };

    let limit = if limit == 0 { 10 } else { limit }.to_string();
    let raw = gh(
        &gh_bin,
        work_dir,
        [
            "issue",
            "list",
            "--limit",
            limit.as_str(),
            "--json",
            "number,title,state,url,labels",
        ],
        GH_TIMEOUT,
    )
    .await?;

    let wire: Vec<WireIssue> = serde_json::from_str(&raw)?;
    Ok(wire
        .into_iter()
        .map(|item| IssueInfo {
            number: item.number,
            title: item.title,
            state: item.state,
            url: item.url,
            labels: item.labels.into_iter().map(|label| label.name).collect(),
        })
        .collect())
}

/// Lists recent GitHub releases in the repository.
pub async fn list_releases(
    work_dir: impl AsRef<Path>,
    limit: usize,
) -> Result<Vec<ReleaseInfo>, Error> {
    let work_dir = work_dir.as_ref();
    let Some(gh_bin) = find_on_path("gh") else {
        return Err(Error::GhNotFound);
    };

    let limit = if limit == 0 { 10 } else { limit }.to_string();
    let raw = gh(
        &gh_bin,
        work_dir,
        [
            "release",
            "list",
            "--limit",
            limit.as_str(),
            "--json",
            "tagName,name,publishedAt,isLatest",
        ],
        GH_TIMEOUT,
    )
    .await?;

    let wire: Vec<WireRelease> = serde_json::from_str(&raw)?;
    Ok(wire
        .into_iter()
        .map(|item| ReleaseInfo {
            tag_name: item.tag_name,
            name: item.name,
            published_at: item.published_at,
            is_latest: item.is_latest,
            url: String::new(),
        })
        .collect())
}

/// Builds a compact, human-readable report for `/gh`.
pub fn format_github_summary(status: &GitHubStatus) -> String {
    if status.repo.is_empty() {
        return "No GitHub remote detected for this workspace.".to_string();
    }

    let mut output = format!("GitHub: {}", status.repo);
    if !status.gh_installed {
        output.push_str(
            "\n(gh CLI not installed — install from https://cli.github.com for PR/CI actions)",
        );
        return output;
    }

    if let Some(pr) = &status.pr {
        let state = if pr.draft { "DRAFT" } else { pr.state.as_str() };
        let _ = write!(output, "\nPR #{} [{}] {}", pr.number, state, pr.title);
        if !pr.checks_state.is_empty() && pr.checks_state != "none" {
            let _ = write!(output, " (checks: {})", pr.checks_state);
        }
        if !pr.url.is_empty() {
            let _ = write!(output, "\n  {}", pr.url);
        }
    } else {
        output.push_str("\nPR: none open for current branch");
    }

    if let Some(run) = &status.latest_run {
        let result = if run.conclusion.is_empty() {
            run.status.as_str()
        } else {
            run.conclusion.as_str()
        };
        let _ = write!(output, "\nCI: {} — {}", run.name, result);
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_missing_remote() {
        let status = GitHubStatus::default();
        assert_eq!(
            format_github_summary(&status),
            "No GitHub remote detected for this workspace."
        );
    }

    #[test]
    fn formats_missing_cli() {
        let status = GitHubStatus {
            repo: "owner/repo".to_string(),
            ..GitHubStatus::default()
        };
        let summary = format_github_summary(&status);
        assert!(summary.contains("GitHub: owner/repo"));
        assert!(summary.contains("gh CLI not installed"));
    }

    #[test]
    fn formats_full_status() {
        let status = GitHubStatus {
            available: true,
            gh_installed: true,
            repo: "owner/repo".to_string(),
            pr: Some(PullRequestInfo {
                number: 42,
                title: "Add sidebar".to_string(),
                state: "OPEN".to_string(),
                url: "https://github.com/owner/repo/pull/42".to_string(),
                draft: false,
                head_ref_name: "feature/sidebar".to_string(),
                checks_state: "passing".to_string(),
                review_decision: "APPROVED".to_string(),
            }),
            latest_run: Some(WorkflowRunInfo {
                name: "ci".to_string(),
                status: "completed".to_string(),
                conclusion: "success".to_string(),
                url: "https://example.test/run".to_string(),
                branch: "main".to_string(),
            }),
            error: String::new(),
        };

        let summary = format_github_summary(&status);
        assert!(summary.contains("PR #42 [OPEN] Add sidebar (checks: passing)"));
        assert!(summary.contains("  https://github.com/owner/repo/pull/42"));
        assert!(summary.contains("CI: ci — success"));
    }

    #[test]
    fn aggregates_check_rollup() {
        let none: Vec<WireCheck> = Vec::new();
        assert_eq!(check_rollup_state(&none), "none");

        let passing = vec![WireCheck {
            conclusion: "SUCCESS".to_string(),
            ..WireCheck::default()
        }];
        assert_eq!(check_rollup_state(&passing), "passing");

        let pending = vec![WireCheck {
            status: "IN_PROGRESS".to_string(),
            ..WireCheck::default()
        }];
        assert_eq!(check_rollup_state(&pending), "pending");

        let failing = vec![
            WireCheck {
                status: "IN_PROGRESS".to_string(),
                ..WireCheck::default()
            },
            WireCheck {
                conclusion: "FAILURE".to_string(),
                ..WireCheck::default()
            },
        ];
        assert_eq!(check_rollup_state(&failing), "failing");
    }

    #[test]
    fn rejects_option_like_refs() {
        assert!(valid_ref("main"));
        assert!(valid_ref("feature/x"));
        assert!(!valid_ref("-x"));
        assert!(!valid_ref("a b"));
        assert!(!valid_ref(""));
    }
}
