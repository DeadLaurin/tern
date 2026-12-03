//! `tern-permission` — Tern's tool-permission engine.
//!
//! This crate answers a single question: may the agent run a particular tool
//! call? It combines a coarse permission [`Mode`] (ask, auto-edit, yolo, plan)
//! with an explicit rule set (per-tool, per-path and per-bash-command globs), a
//! separate [`WebPolicy`], and a set of built-in deny rules that are always
//! active unless explicitly disabled.
//!
//! Evaluation order is deliberately deny-first so that a broad allow rule can
//! never override a deny rule or a built-in safety guard.
//!
//! # Example
//!
//! ```
//! use tern_permission::{CheckRequest, Engine, Mode, Policy};
//!
//! let engine = Engine::new(Policy {
//!     mode: Mode::AutoEdit,
//!     work_dir: Some("/work/project".into()),
//!     ..Policy::default()
//! });
//!
//! // File writes inside the workspace are auto-approved in auto-edit mode.
//! let decision = engine.check(&CheckRequest::new("write").with_path("src/main.rs"));
//! assert!(decision.is_allow());
//!
//! // Destructive commands are always denied, whatever the mode.
//! let decision = engine.check(&CheckRequest::new("bash").with_command("rm -rf /"));
//! assert!(decision.is_deny());
//! ```
//!
//! Modules:
//!
//! * [`permission`] — modes, decisions, policies, session grants and the engine
//! * [`rules`] — glob matching, path matching and the built-in deny rules
//! * [`shellparse`] — POSIX-shell aware command analysis
//! * [`bash`] — the conservative read-only command allowlist
//! * [`diff`] — unified diff generation for approval previews

pub mod bash;
pub mod diff;
pub mod permission;
pub mod rules;
pub mod shellparse;

pub use bash::is_read_only_bash_command;
pub use diff::unified_diff;
pub use permission::{
    Approval, Approver, CheckRequest, ConfigError, Decision, DecisionKind, Engine, GrantKey, Mode,
    Policy, WebPolicy,
};
pub use rules::{
    DEFAULT_DENY_BASH_PATTERNS, DEFAULT_DENY_WRITE_PATHS, default_bash_deny_reason, expand_home,
    is_inside_workspace, is_path_abs, is_protected_target, match_allow_bash, match_any_bash,
    match_any_glob, match_any_path, path_glob_match, resolve_path_symlink_aware, wildcard_match,
};
pub use shellparse::{
    ShellAnalysis, ShellError, ShellWord, SimpleCommand, Word, allow_command_texts, analyze_shell,
    collapse_spaces, command_texts_for_deny, is_assignment, shell_segments, strip_command_prefixes,
};
