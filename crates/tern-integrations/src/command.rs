//! Child-process helpers shared by the Git, GitHub, and Cloudflare integrations.
//!
//! Every integration shells out to an external CLI. This module centralises the
//! tricky parts: non-interactive environment defaults, separated stdout/stderr,
//! hard timeouts, and a PATH lookup that ignores repo-local binaries.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use thiserror::Error;
use tokio::process::Command;

/// Environment defaults that keep tools from opening pagers or prompting on a
/// terminal that does not exist.
const NON_INTERACTIVE_DEFAULTS: [(&str, &str); 4] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("CI", "true"),
];

/// Error returned by [`run_command`].
///
/// The human-readable message already names the program and its arguments, so
/// callers can surface it directly. The captured streams and timeout flag stay
/// available for callers that need more detail.
#[derive(Debug, Error)]
#[error("{message}")]
pub struct CommandError {
    message: String,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

impl CommandError {
    fn new(message: String, stdout: String, stderr: String, timed_out: bool) -> Self {
        Self {
            message,
            stdout,
            stderr,
            timed_out,
        }
    }

    /// Captured stdout, with trailing line endings removed.
    pub fn stdout(&self) -> &str {
        &self.stdout
    }

    /// Captured stderr, trimmed of surrounding whitespace.
    pub fn stderr(&self) -> &str {
        &self.stderr
    }

    /// Whether the child was killed because it exceeded the timeout.
    pub fn timed_out(&self) -> bool {
        self.timed_out
    }
}

/// Runs `program` in `work_dir` and returns trimmed stdout.
///
/// stdin is closed, stdout and stderr are captured separately (so warnings on
/// stderr never corrupt JSON on stdout), and interactive defaults are applied
/// unless the parent already set them. When `timeout` is non-zero the child is
/// killed if it does not finish in time.
pub async fn run_command<S: AsRef<OsStr>>(
    work_dir: impl AsRef<Path>,
    program: impl AsRef<OsStr>,
    args: impl IntoIterator<Item = S>,
    timeout: Duration,
) -> Result<String, CommandError> {
    let work_dir = work_dir.as_ref();
    let program_os = program.as_ref();
    let args: Vec<OsString> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect();

    let mut cmd = Command::new(program_os);
    if !work_dir.as_os_str().is_empty() {
        cmd.current_dir(work_dir);
    }
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_non_interactive_env(&mut cmd);

    let program = program_os.to_string_lossy();
    let joined = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");

    let output = if timeout.is_zero() {
        match cmd.output().await {
            Ok(output) => output,
            Err(err) => {
                let message = format!("{program} {joined}: {err}");
                return Err(CommandError::new(
                    message,
                    String::new(),
                    String::new(),
                    false,
                ));
            }
        }
    } else {
        match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                let message = format!("{program} {joined}: {err}");
                return Err(CommandError::new(
                    message,
                    String::new(),
                    String::new(),
                    false,
                ));
            }
            Err(_) => {
                let message = format!("{program} {joined}: timed out after {timeout:?}");
                return Err(CommandError::new(
                    message,
                    String::new(),
                    String::new(),
                    true,
                ));
            }
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if output.status.success() {
        return Ok(stdout);
    }

    let detail = if !stderr.is_empty() {
        stderr.clone()
    } else {
        stdout.trim().to_string()
    };
    let message = if detail.is_empty() {
        format!(
            "{program} {joined}: exit status {}",
            exit_status(&output.status)
        )
    } else {
        format!("{program} {joined}: {detail}")
    };
    Err(CommandError::new(message, stdout, stderr, false))
}

fn exit_status(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => code.to_string(),
        None => "terminated by signal".to_string(),
    }
}

fn apply_non_interactive_env(cmd: &mut Command) {
    let present: HashSet<String> = std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .map(|key| key.to_uppercase())
        .collect();
    for (key, value) in NON_INTERACTIVE_DEFAULTS {
        if !present.contains(key) {
            cmd.env(key, value);
        }
    }
}

/// Locates `program` on the process `PATH`, returning an absolute path.
///
/// Relative `PATH` entries are ignored so a repository cannot influence which
/// binary is executed by adding `.` or `./node_modules/.bin` to `PATH`.
pub fn find_on_path(program: &str) -> Option<PathBuf> {
    find_on_path_in(program, std::env::var_os("PATH").as_deref())
}

/// Like [`find_on_path`], but searches an explicit `PATH` value.
pub(crate) fn find_on_path_in(program: &str, search_path: Option<&OsStr>) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }

    if program.contains('/') || (cfg!(windows) && program.contains('\\')) {
        let candidate = Path::new(program);
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }

    let search_path = search_path?;
    for dir in std::env::split_paths(search_path) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        for name in candidate_names(program) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn candidate_names(program: &str) -> Vec<String> {
    vec![program.to_string()]
}

#[cfg(windows)]
fn candidate_names(program: &str) -> Vec<String> {
    if Path::new(program).extension().is_some() {
        return vec![program.to_string()];
    }
    let extensions = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string());
    extensions
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| format!("{program}{extension}"))
        .collect()
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn separates_stderr_from_stdout() {
        let dir = TempDir::new().unwrap();

        let stdout = run_command(
            dir.path(),
            "sh",
            ["-c", r#"echo 'warning: noisy' >&2; printf '{"ok":true}'"#],
            Duration::from_secs(15),
        )
        .await
        .expect("run_command");
        assert_eq!(stdout, r#"{"ok":true}"#);

        let err = run_command(
            dir.path(),
            "sh",
            ["-c", "echo 'boom happened' >&2; exit 3"],
            Duration::from_secs(15),
        )
        .await
        .expect_err("failing command");
        assert!(err.to_string().contains("boom happened"));
        assert!(!err.timed_out());
    }

    #[tokio::test]
    async fn reports_timeouts() {
        let dir = TempDir::new().unwrap();
        let err = run_command(
            dir.path(),
            "sh",
            ["-c", "sleep 5"],
            Duration::from_millis(20),
        )
        .await
        .expect_err("command must time out");
        assert!(err.timed_out());
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn ignores_relative_path_entries() {
        let dir = TempDir::new().unwrap();
        let filename = if cfg!(windows) { "tool.cmd" } else { "tool" };
        let script = dir.path().join(filename);
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }

        assert!(find_on_path_in("tool", Some(OsStr::new("."))).is_none());
        assert!(find_on_path_in("tool", Some(dir.path().as_os_str())).is_some());
    }
}
