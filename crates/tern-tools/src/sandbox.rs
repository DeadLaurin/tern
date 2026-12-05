//! Optional OS-level sandboxing for shell commands.
//!
//! The bash tool executes arbitrary commands, which can read credentials or
//! modify files outside the workspace. When a sandbox policy is enabled and a
//! supported backend is available, [`wrap_command`] rewrites the spawn so the
//! command runs inside a kernel-enforced sandbox:
//!
//! * macOS uses Seatbelt profiles through `/usr/bin/sandbox-exec`.
//! * Linux uses bubblewrap (`bwrap`) when it is installed.
//!
//! Both backends keep the whole filesystem readable and executable so builds
//! and language servers keep working, while writes are restricted to the
//! workspace, the temporary directories, and character devices such as
//! `/dev/null`. Network access can be denied independently.
//!
//! The default policy is disabled, so wrapping is a no-op unless a caller
//! explicitly opts in.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Absolute path of the macOS Seatbelt launcher.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Configures whether shell commands run inside an OS sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxPolicy {
    /// Enables sandboxing when a backend is available.
    pub enabled: bool,
    /// Allows outbound network access from sandboxed commands.
    pub allow_network: bool,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_network: true,
        }
    }
}

impl SandboxPolicy {
    /// Returns a disabled policy that leaves commands untouched.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Returns an enabled policy with the given network access.
    pub fn enabled(allow_network: bool) -> Self {
        Self {
            enabled: true,
            allow_network,
        }
    }
}

/// Searches `PATH` for an executable named `name`.
///
/// The lookup is intentionally tiny: it only needs to answer whether a
/// backend or language server is installed.
pub(crate) fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Returns the active sandbox backend name: `"sandbox-exec"`, `"bwrap"`, or
/// `"none"` when the platform has no supported backend installed.
pub fn sandbox_backend() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        if Path::new(SANDBOX_EXEC).exists() {
            return "sandbox-exec";
        }
    }
    #[cfg(target_os = "linux")]
    {
        if find_in_path("bwrap").is_some() {
            return "bwrap";
        }
    }
    "none"
}

/// Escapes a path so it can be embedded in a quoted Seatbelt string.
#[cfg(any(target_os = "macos", test))]
fn escape_profile_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

#[cfg(any(target_os = "macos", test))]
fn seatbelt_profile(work_dir: &Path, allow_network: bool) -> String {
    let canonical = work_dir
        .canonicalize()
        .unwrap_or_else(|_| work_dir.to_path_buf());
    let mut writable: Vec<String> = vec![
        canonical.display().to_string(),
        work_dir.display().to_string(),
        "/tmp".to_string(),
        "/private/tmp".to_string(),
        "/private/var/folders".to_string(),
    ];
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        let tmpdir = tmpdir.to_string_lossy().into_owned();
        if !tmpdir.is_empty() {
            writable.push(tmpdir);
        }
    }
    // Keep the profile deterministic and free of duplicates.
    writable.sort();
    writable.dedup();

    let mut profile = String::from("(version 1)\n(allow default)\n(deny file-write*)\n");
    for path in &writable {
        profile.push_str(&format!(
            "(allow file-write* (subpath \"{}\"))\n",
            escape_profile_path(path)
        ));
    }
    for device in ["/dev/null", "/dev/tty"] {
        profile.push_str(&format!(
            "(allow file-write* (literal \"{}\"))\n",
            escape_profile_path(device)
        ));
    }
    profile.push_str("(allow file-write* (subpath \"/dev/fd\"))\n");
    if !allow_network {
        profile.push_str("(deny network*)\n");
    }
    profile
}

/// Rewrites `(program, args)` so the command runs inside the sandbox
/// described by `policy`.
///
/// When the policy is disabled, or no backend is available, the original
/// command is returned unchanged. The working directory is passed separately
/// because both backends need it in their profile or bind mounts.
pub fn wrap_command(
    work_dir: &Path,
    program: &str,
    args: &[String],
    policy: &SandboxPolicy,
) -> (String, Vec<String>) {
    if !policy.enabled {
        return (program.to_string(), args.to_vec());
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new(SANDBOX_EXEC).exists() {
            let profile = seatbelt_profile(work_dir, policy.allow_network);
            let mut out = Vec::with_capacity(args.len() + 3);
            out.push("-p".to_string());
            out.push(profile);
            out.push(program.to_string());
            out.extend(args.iter().cloned());
            return (SANDBOX_EXEC.to_string(), out);
        }
    }

    #[cfg(target_os = "linux")]
    {
        if find_in_path("bwrap").is_some() {
            let dir = work_dir.display().to_string();
            let mut out: Vec<String> = [
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
                "--bind",
                &dir,
                &dir,
                "--chdir",
                &dir,
            ]
            .iter()
            .map(|value| (*value).to_string())
            .collect();
            if !policy.allow_network {
                out.push("--unshare-net".to_string());
            }
            out.push("--".to_string());
            out.push(program.to_string());
            out.extend(args.iter().cloned());
            return ("bwrap".to_string(), out);
        }
    }

    let _ = (work_dir, program, args);
    (program.to_string(), args.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_disabled_and_permissive() {
        let policy = SandboxPolicy::default();
        assert!(!policy.enabled);
        assert!(policy.allow_network);
        assert_eq!(policy, SandboxPolicy::disabled());
        assert_eq!(
            SandboxPolicy::enabled(false),
            SandboxPolicy {
                enabled: true,
                allow_network: false
            }
        );
    }

    #[test]
    fn disabled_policy_passes_through_untouched() {
        let program = "sh";
        let args = vec!["-c".to_string(), "echo hi".to_string()];
        let (wrapped_program, wrapped_args) = wrap_command(
            Path::new("/tmp/workspace"),
            program,
            &args,
            &SandboxPolicy::disabled(),
        );
        assert_eq!(wrapped_program, program);
        assert_eq!(wrapped_args, args);
    }

    #[test]
    fn policy_roundtrips_through_serde() {
        let policy = SandboxPolicy::enabled(false);
        let text = serde_json::to_string(&policy).unwrap();
        assert_eq!(text, r#"{"enabled":true,"allow_network":false}"#);
        let decoded: SandboxPolicy = serde_json::from_str(&text).unwrap();
        assert_eq!(decoded, policy);
    }

    #[test]
    fn backend_is_one_of_the_known_names() {
        let backend = sandbox_backend();
        assert!(
            matches!(backend, "sandbox-exec" | "bwrap" | "none"),
            "{backend}"
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            backend,
            if Path::new(SANDBOX_EXEC).exists() {
                "sandbox-exec"
            } else {
                "none"
            }
        );
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn seatbelt_profile_contains_workspace_and_write_denials() {
        let profile = seatbelt_profile(Path::new("/tmp/sandbox test"), true);
        assert!(profile.starts_with("(version 1)"), "{profile}");
        assert!(profile.contains("(deny file-write*)"), "{profile}");
        assert!(
            profile.contains("(subpath \"/tmp/sandbox test\")"),
            "{profile}"
        );
        assert!(profile.contains("(subpath \"/tmp\")"), "{profile}");
        assert!(
            profile.contains("(subpath \"/private/var/folders\")"),
            "{profile}"
        );
        assert!(profile.contains("(literal \"/dev/null\")"), "{profile}");
        assert!(profile.contains("(subpath \"/dev/fd\")"), "{profile}");
        assert!(!profile.contains("(deny network*)"), "{profile}");
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn seatbelt_profile_denies_network_and_escapes_paths() {
        let profile = seatbelt_profile(Path::new("/tmp/we\"ird\\path"), false);
        assert!(profile.contains("(deny network*)"), "{profile}");
        assert!(profile.contains("we\\\"ird\\\\path"), "{profile}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn enabled_policy_wraps_with_sandbox_exec_on_macos() {
        if !Path::new(SANDBOX_EXEC).exists() {
            return;
        }
        let args = vec!["-c".to_string(), "true".to_string()];
        let (program, wrapped) = wrap_command(
            Path::new("/tmp"),
            "sh",
            &args,
            &SandboxPolicy::enabled(true),
        );
        assert_eq!(program, SANDBOX_EXEC);
        assert_eq!(wrapped[0], "-p");
        assert!(wrapped[1].contains("(deny file-write*)"), "{}", wrapped[1]);
        assert_eq!(wrapped[2], "sh");
        assert_eq!(&wrapped[3..], args.as_slice());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enabled_policy_wraps_with_bwrap_on_linux() {
        let args = vec!["-c".to_string(), "true".to_string()];
        let dir = Path::new("/tmp/workspace");
        let (program, wrapped) = wrap_command(dir, "sh", &args, &SandboxPolicy::enabled(false));
        if find_in_path("bwrap").is_some() {
            assert_eq!(program, "bwrap");
            assert!(wrapped.iter().any(|arg| arg == "--ro-bind"));
            assert!(wrapped.iter().any(|arg| arg == "--unshare-net"));
            assert_eq!(wrapped.last().map(String::as_str), Some("true"));
        } else {
            assert_eq!(program, "sh");
            assert_eq!(wrapped, args);
        }
    }

    #[test]
    fn escape_only_touches_quotes_and_backslashes() {
        assert_eq!(escape_profile_path("a/b c"), "a/b c");
        assert_eq!(escape_profile_path("a\"b"), "a\\\"b");
        assert_eq!(escape_profile_path("a\\b"), "a\\\\b");
    }
}
