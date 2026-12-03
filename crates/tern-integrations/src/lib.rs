//! `tern-integrations` — lightweight Git, GitHub, and Cloudflare integrations.
//!
//! This crate ports Go's `internal/integrations` package. It backs the TUI and
//! Web UI sidebars plus the `/git`, `/gh`, and `/cf` slash commands.
//!
//! # Safety model
//!
//! Every integration shells out to a CLI that can mutate the workspace,
//! network, or cloud account. The port therefore keeps the original hardening:
//!
//! - user-controlled values are passed as separate argv tokens after `--`, so
//!   they can never be parsed as options;
//! - refs, branch names, and Cloudflare project names are validated before they
//!   reach a command line or URL;
//! - workspace-relative paths go through [`tern_safepath`], which rejects
//!   traversal and symlink escapes;
//! - untracked files are read through a capped, symlink-rejecting reader;
//! - every child process runs non-interactively with a hard timeout.
//!
//! # Modules
//!
//! - [`git`] — status, diff, stage/unstage, commit and push, plus LLM-assisted
//!   commit-message drafting.
//! - [`github`] — `gh` detection, PR/issue/release listings, and status output.
//! - [`cloudflare`] — `wrangler` detection, deployment, and Pages status.
//! - [`command`] — the shared child-process runner and PATH lookup.

pub mod cloudflare;
pub mod command;
pub mod git;
pub mod github;

#[cfg(test)]
pub(crate) mod test_support;

pub use cloudflare::{
    CF_DEPLOY_TIMEOUT, CloudflareDeploy, CloudflareStatus, deploy_cloudflare, detect_cloudflare,
    fetch_latest_pages_deployment, find_wrangler, format_cloudflare_summary, strip_json_comments,
    valid_cloudflare_project_name,
};
pub use command::{CommandError, find_on_path, run_command};
pub use git::{
    CommitResult, DEFAULT_GIT_TIMEOUT, DRAFT_TIMEOUT, FileChange, GitStatus, MAX_DIFF_BYTES,
    PUSH_TIMEOUT, clean_commit_message, commit, commit_and_push, diff, draft_commit_message,
    fallback_commit_message, parse_github_slug, push, stage, status, unstage, valid_push_branch,
};
pub use github::{
    GH_CREATE_PR_TIMEOUT, GH_TIMEOUT, GitHubStatus, IssueInfo, PullRequestInfo, ReleaseInfo,
    WorkflowRunInfo, create_pr, format_github_summary, get_github_status, list_issues, list_prs,
    list_releases,
};

use thiserror::Error;

/// Errors returned by the integrations.
#[derive(Debug, Error)]
pub enum Error {
    /// A git command was requested without a workspace directory.
    #[error("workDir is empty")]
    EmptyWorkDir,

    /// An empty commit message was supplied.
    #[error("commit message is required")]
    CommitMessageRequired,

    /// The directory is not inside a git working tree.
    #[error("not a git repository")]
    NotGitRepository,

    /// There is nothing staged or unstaged to commit.
    #[error("no changes to commit")]
    NoChanges,

    /// The GitHub CLI is not installed (used by status helpers).
    #[error("gh CLI not found")]
    GhNotFound,

    /// The GitHub CLI is not installed (actionable message for PR creation).
    #[error("gh CLI not found (install from https://cli.github.com)")]
    GhNotFoundInstall,

    /// A pull-request title was empty.
    #[error("PR title is required")]
    PrTitleRequired,

    /// A ref/branch-like value could be confused with a command-line option.
    #[error("invalid ref {value:?}: must not start with '-' or contain whitespace")]
    InvalidRef { value: String },

    /// A value contains a NUL byte and cannot be passed to a child process.
    #[error("invalid argument: {message}")]
    InvalidArgument { message: String },

    /// No `wrangler.toml`, `wrangler.json`, or `wrangler.jsonc` was found.
    #[error("no wrangler.toml, wrangler.json, or wrangler.jsonc found in workspace")]
    NoWranglerConfig,

    /// The `wrangler` CLI is not installed on an absolute `PATH` entry.
    #[error("wrangler CLI not found on PATH; install it with: npm i -g wrangler")]
    WranglerNotFound,

    /// A Cloudflare project name contains characters that are unsafe in URLs
    /// or on a `wrangler` command line.
    #[error("invalid Cloudflare project name {value:?}: only [a-zA-Z0-9_-] are allowed")]
    InvalidProjectName { value: String },

    /// A Cloudflare account identifier contains URL delimiters or whitespace.
    #[error("invalid Cloudflare account id {value:?}")]
    InvalidAccountId { value: String },

    /// A Pages output directory would be parsed as a `wrangler` option.
    #[error("invalid pages_build_output_dir {value:?}: must not start with '-'")]
    InvalidPagesDirLeadingDash { value: String },

    /// A Pages output directory resolves outside the workspace.
    #[error("invalid pages_build_output_dir {value:?}: {source}")]
    InvalidPagesDir {
        value: String,
        #[source]
        source: tern_safepath::SafePathError,
    },

    /// The Cloudflare REST API returned a non-200 status.
    #[error("cloudflare api {status}")]
    CloudflareApi { status: u16 },

    /// A free-form integration error (for example a detected-config problem).
    #[error("{0}")]
    Message(String),

    /// A child process failed, timed out, or could not be started.
    #[error(transparent)]
    Command(#[from] CommandError),

    /// Safe path resolution rejected a workspace path.
    #[error(transparent)]
    SafePath(#[from] tern_safepath::SafePathError),

    /// JSON from `gh` or the Cloudflare API could not be decoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// A filesystem operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
